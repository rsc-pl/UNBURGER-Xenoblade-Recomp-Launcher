// SPDX-License-Identifier: GPL-3.0-or-later
//! Host filesystem seam: atomic persistence, advisory locks, directory links, path validation
//! and image identity.
//!
//! Linux keeps the existing POSIX behavior (atomic rename, `flock`, symlinks, ELF identity).
//! Windows uses unique-temporary atomic replacement with bounded retries, `LockFileEx` advisory
//! locks, NTFS directory junctions, case-insensitive path comparison and PE identity. The pure
//! path validator and archive rules are shared and run on both hosts.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::image::{image_identity_from_path, ImageError, ImageIdentity, PeIdentity};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveEntryKind {
    File,
    Directory,
    Symlink,
    Reparse,
    Hardlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathReject {
    EmptyComponent,
    ControlChar,
    Backslash,
    DriveOrColon,
    Absolute,
    DotComponent,
    TrailingDotOrSpace,
    ReservedName,
    CaseCollision,
    ReparsePoint,
}

impl PathReject {
    pub const fn as_str(self) -> &'static str {
        match self {
            PathReject::EmptyComponent => "empty_component",
            PathReject::ControlChar => "control_char",
            PathReject::Backslash => "backslash",
            PathReject::DriveOrColon => "drive_or_colon",
            PathReject::Absolute => "absolute",
            PathReject::DotComponent => "dot_component",
            PathReject::TrailingDotOrSpace => "trailing_dot_or_space",
            PathReject::ReservedName => "reserved_name",
            PathReject::CaseCollision => "case_collision",
            PathReject::ReparsePoint => "reparse_point",
        }
    }
}

impl fmt::Display for PathReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for PathReject {}

const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate one forward-slash archive entry against Windows rules. `existing` holds entries
/// already present in the destination and is compared with Unicode case folding.
pub fn validate_archive_entry(
    entry: &str,
    existing: &BTreeSet<String>,
    kind: ArchiveEntryKind,
) -> Result<(), PathReject> {
    if matches!(kind, ArchiveEntryKind::Symlink | ArchiveEntryKind::Reparse) {
        return Err(PathReject::ReparsePoint);
    }
    if entry.is_empty() {
        return Err(PathReject::EmptyComponent);
    }
    if entry
        .chars()
        .any(|character| (character as u32) < 32 || character as u32 == 127)
    {
        return Err(PathReject::ControlChar);
    }
    if entry.contains('\\') {
        return Err(PathReject::Backslash);
    }
    if entry.contains(':') {
        return Err(PathReject::DriveOrColon);
    }
    if entry.starts_with('/') {
        return Err(PathReject::Absolute);
    }
    let parts: Vec<&str> = entry.split('/').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(PathReject::EmptyComponent);
    }
    for part in &parts {
        if *part == "." || *part == ".." {
            return Err(PathReject::DotComponent);
        }
        if part.trim_end_matches([' ', '.']).len() != part.len() {
            return Err(PathReject::TrailingDotOrSpace);
        }
        let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
        if RESERVED_NAMES.contains(&stem.as_str()) {
            return Err(PathReject::ReservedName);
        }
    }
    let folded = entry.to_lowercase();
    if existing
        .iter()
        .any(|existing_entry| existing_entry.to_lowercase() == folded)
    {
        return Err(PathReject::CaseCollision);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostFsError {
    Io(String),
    Locked(PathBuf),
    TimedOut(PathBuf),
    Unsupported(String),
    InvalidImage(String),
}

impl fmt::Display for HostFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostFsError::Io(message) => f.write_str(message),
            HostFsError::Locked(path) => {
                write!(f, "{} is locked by another process", path.display())
            }
            HostFsError::TimedOut(path) => {
                write!(f, "timed out waiting for the lock on {}", path.display())
            }
            HostFsError::Unsupported(message) => f.write_str(message),
            HostFsError::InvalidImage(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for HostFsError {}

impl From<ImageError> for HostFsError {
    fn from(error: ImageError) -> Self {
        HostFsError::InvalidImage(error.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirLinkOutcome {
    Symlink,
    Junction,
    CopyFallback,
}

/// Classification of one directory entry without following a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathEntryKind {
    Absent,
    Directory,
    File,
    Junction {
        target: PathBuf,
    },
    Symlink {
        target: PathBuf,
        relative: bool,
        directory: bool,
    },
    OtherReparse {
        tag: u32,
    },
    Other,
}

impl PathEntryKind {
    pub fn is_link(&self) -> bool {
        matches!(
            self,
            PathEntryKind::Junction { .. } | PathEntryKind::Symlink { .. }
        )
    }

    pub fn is_reparse(&self) -> bool {
        matches!(
            self,
            PathEntryKind::Junction { .. }
                | PathEntryKind::Symlink { .. }
                | PathEntryKind::OtherReparse { .. }
        )
    }

    pub fn link_target(&self) -> Option<&Path> {
        match self {
            PathEntryKind::Junction { target } | PathEntryKind::Symlink { target, .. } => {
                Some(target)
            }
            _ => None,
        }
    }
}

/// Inspect `path` without following a directory link. A missing path is `Absent`, not an error.
pub fn inspect_path_entry(path: &Path) -> Result<PathEntryKind, HostFsError> {
    #[cfg(windows)]
    {
        windows_impl::inspect_path_entry(path)
    }
    #[cfg(not(windows))]
    {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_symlink() {
                    let target = fs::read_link(path).map_err(|error| {
                        HostFsError::Io(format!("could not read link {}: {error}", path.display()))
                    })?;
                    Ok(PathEntryKind::Symlink {
                        relative: target.is_relative(),
                        target,
                        directory: false,
                    })
                } else if metadata.is_dir() {
                    Ok(PathEntryKind::Directory)
                } else if metadata.is_file() {
                    Ok(PathEntryKind::File)
                } else {
                    Ok(PathEntryKind::Other)
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PathEntryKind::Absent),
            Err(error) => Err(HostFsError::Io(format!(
                "could not inspect {}: {error}",
                path.display()
            ))),
        }
    }
}

/// Remove an empty ordinary directory. Never removes a non-empty directory and never follows a
/// directory link.
pub fn remove_empty_directory(path: &Path) -> Result<(), HostFsError> {
    #[cfg(windows)]
    {
        windows_impl::remove_empty_directory(path)
    }
    #[cfg(not(windows))]
    {
        fs::remove_dir(path).map_err(|error| {
            HostFsError::Io(format!("could not remove {}: {error}", path.display()))
        })
    }
}

/// Make `<install>/<name>` a read-only directory link to `source`.
///
/// An existing view accepted by `valid` is kept. An empty directory is removed and replaced. On
/// Unix a stale or non-valid symlink is refused with the historical message; on Windows a stale
/// junction or symlink is removed without touching its target and recreated as a junction.
pub fn ensure_directory_link(
    install_root: &Path,
    name: &'static str,
    source: &Path,
    valid: impl Fn(&Path) -> bool,
    label: &str,
) -> Result<bool, String> {
    let link = install_root.join(name);
    #[cfg(not(windows))]
    {
        match fs::symlink_metadata(&link) {
            Ok(meta) => {
                if valid(&link) {
                    return Ok(false);
                }
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    let empty = fs::read_dir(&link)
                        .map(|mut entries| entries.next().is_none())
                        .unwrap_or(false);
                    if empty {
                        fs::remove_dir(&link).map_err(|error| {
                            format!("could not remove {}: {error}", link.display())
                        })?;
                    } else {
                        return Err(format!(
                            "{} already exists but does not contain the expected {label} data; move it aside and run Setup again",
                            link.display()
                        ));
                    }
                } else {
                    return Err(format!(
                        "{} already exists but is not a usable {label} {name} link; move it aside and run Setup again",
                        link.display()
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not inspect {}: {error}", link.display())),
        }
        fs::create_dir_all(install_root)
            .map_err(|error| format!("could not create {}: {error}", install_root.display()))?;
        link_dir_or_copy(source, &link).map_err(|error| {
            format!(
                "could not link {} -> {}: {error}",
                link.display(),
                source.display()
            )
        })?;
        Ok(true)
    }
    #[cfg(windows)]
    {
        let host = SystemHostFs;
        match inspect_path_entry(&link) {
            Ok(kind) => {
                if valid(&link) {
                    return Ok(false);
                }
                match kind {
                    PathEntryKind::Absent => {}
                    PathEntryKind::Directory => {
                        let mut entries = fs::read_dir(&link).map_err(|error| {
                            format!("could not inspect {}: {error}", link.display())
                        })?;
                        if entries.next().is_none() {
                            remove_empty_directory(&link).map_err(|error| {
                                format!("could not remove {}: {error}", link.display())
                            })?;
                        } else {
                            return Err(format!(
                                "{} already exists but does not contain the expected {label} data; move it aside and run Setup again",
                                link.display()
                            ));
                        }
                    }
                    PathEntryKind::Junction { .. } | PathEntryKind::Symlink { .. } => {
                        host.remove_link(&link).map_err(|error| {
                            format!(
                                "could not replace the existing {label} {name} link {}: {error}",
                                link.display()
                            )
                        })?;
                    }
                    PathEntryKind::File | PathEntryKind::Other => {
                        return Err(format!(
                            "{} already exists but is not a usable {label} {name} link; move it aside and run Setup again",
                            link.display()
                        ));
                    }
                    PathEntryKind::OtherReparse { tag } => {
                        return Err(format!(
                            "{} is an unsupported reparse point (tag 0x{tag:08X}); move it aside and run Setup again",
                            link.display()
                        ));
                    }
                }
            }
            Err(error) => return Err(format!("could not inspect {}: {error}", link.display())),
        }
        fs::create_dir_all(install_root)
            .map_err(|error| format!("could not create {}: {error}", install_root.display()))?;
        link_dir_or_copy(source, &link).map_err(|error| {
            format!(
                "could not link {} -> {}: {error}",
                link.display(),
                source.display()
            )
        })?;
        Ok(true)
    }
}

/// Link `link` to `source` when the filesystem supports directory links, or fall back to a
/// staged directory copy on filesystems without reparse/symlink support (such as exFAT/FAT32).
pub fn link_dir_or_copy(source: &Path, link: &Path) -> Result<DirLinkOutcome, HostFsError> {
    link_dir_with_fallback(&SystemHostFs, source, link)
}

fn link_dir_with_fallback(
    host: &dyn HostFs,
    source: &Path,
    link: &Path,
) -> Result<DirLinkOutcome, HostFsError> {
    match host.link_dir(source, link) {
        Ok(outcome) => Ok(outcome),
        Err(HostFsError::Unsupported(_)) => {
            copy_dir_via_staging(source, link)?;
            Ok(DirLinkOutcome::CopyFallback)
        }
        Err(error) => Err(error),
    }
}

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        const RETRY_DELAYS_MS: [u64; 5] = [20, 50, 100, 200, 400];
        let mut attempt = 0;
        loop {
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < RETRY_DELAYS_MS.len()
                        && matches!(error.raw_os_error(), Some(5) | Some(32)) =>
                {
                    std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

fn copy_dir_via_staging(source: &Path, dest: &Path) -> Result<(), HostFsError> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !source.is_dir() {
        return Err(HostFsError::Io(format!(
            "cannot copy missing directory {}",
            source.display()
        )));
    }
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        HostFsError::Io(format!("could not create {}: {error}", parent.display()))
    })?;
    let staging = loop {
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".link-copy-tmp-{}-{counter}",
            std::process::id()
        ));
        if !candidate.exists() {
            break candidate;
        }
    };
    let result = (|| -> Result<(), HostFsError> {
        copy_dir_recursive(source, &staging)?;
        rename_with_retry(&staging, dest).map_err(|error| {
            HostFsError::Io(format!(
                "could not move staged copy {} to {}: {error}",
                staging.display(),
                dest.display()
            ))
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn copy_dir_recursive(source: &Path, dest: &Path) -> Result<(), HostFsError> {
    fs::create_dir_all(dest).map_err(|error| {
        HostFsError::Io(format!("could not create {}: {error}", dest.display()))
    })?;
    let entries = fs::read_dir(source).map_err(|error| {
        HostFsError::Io(format!("could not read {}: {error}", source.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            HostFsError::Io(format!(
                "could not read entry in {}: {error}",
                source.display()
            ))
        })?;
        let src_path = entry.path();
        let dst_path = dest.join(entry.file_name());
        let meta = fs::metadata(&src_path).map_err(|error| {
            HostFsError::Io(format!("could not inspect {}: {error}", src_path.display()))
        })?;
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|error| {
                HostFsError::Io(format!(
                    "could not copy {} to {}: {error}",
                    src_path.display(),
                    dst_path.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// Create a directory link that stores a relative target on Unix.
///
/// A relative link stays valid when the containing tree is renamed during a publish swap, so it
/// is used for extracted dump trees on Unix. NTFS junctions can only name absolute targets; on
/// Windows this helper resolves `relative` against the link's parent and creates a junction, so
/// callers whose tree is later renamed must create the link after the final rename.
pub fn link_relative_dir(relative: &Path, link: &Path) -> Result<DirLinkOutcome, HostFsError> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            HostFsError::Io(format!("could not create {}: {error}", parent.display()))
        })?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(relative, link).map_err(|error| {
            HostFsError::Io(format!(
                "could not link {} -> {}: {error}",
                link.display(),
                relative.display()
            ))
        })?;
        Ok(DirLinkOutcome::Symlink)
    }
    #[cfg(windows)]
    {
        let base = link
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let resolved = if relative.is_absolute() {
            relative.to_path_buf()
        } else {
            base.join(relative)
        };
        match windows_impl::link_dir(&resolved, link) {
            Ok(outcome) => Ok(outcome),
            Err(HostFsError::Unsupported(_)) => {
                copy_dir_via_staging(&resolved, link)?;
                Ok(DirLinkOutcome::CopyFallback)
            }
            Err(error) => Err(error),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (relative, link);
        Err(HostFsError::Unsupported(
            "relative directory links are not implemented on this host".into(),
        ))
    }
}

/// One held advisory lock. Releasing happens on drop or explicit `release`.
pub trait HostLock: Send {
    fn release(&mut self);
}

/// The platform filesystem surface used by Setup, updates and Play.
pub trait HostFs: Send + Sync {
    fn free_bytes(&self, path: &Path) -> Result<Option<u64>, HostFsError>;
    fn available_memory(&self) -> Result<Option<u64>, HostFsError>;
    fn atomic_write(&self, path: &Path, bytes: &[u8]) -> Result<(), HostFsError>;
    fn atomic_replace(&self, staged: &Path, target: &Path) -> Result<(), HostFsError>;
    fn advisory_lock(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Box<dyn HostLock>, HostFsError>;
    fn link_dir(&self, target: &Path, link: &Path) -> Result<DirLinkOutcome, HostFsError>;
    fn remove_link(&self, link: &Path) -> Result<(), HostFsError>;
    fn is_reparse(&self, path: &Path) -> bool;
    fn same_path(&self, left: &Path, right: &Path) -> bool;
    fn validate_archive_entry(
        &self,
        entry: &str,
        existing: &BTreeSet<String>,
        kind: ArchiveEntryKind,
    ) -> Result<(), PathReject> {
        validate_archive_entry(entry, existing, kind)
    }
    fn image_identity(&self, path: &Path) -> Result<ImageIdentity, HostFsError>;
    fn pe_identity(&self, path: &Path) -> Result<PeIdentity, HostFsError>;
    fn find_executable(&self, name: &str) -> Option<PathBuf>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHostFs;

impl SystemHostFs {
    pub fn new() -> Self {
        Self
    }
}

fn unique_temp_sibling(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{name}.{}.{counter}.tmp", std::process::id()))
}

impl HostFs for SystemHostFs {
    fn free_bytes(&self, path: &Path) -> Result<Option<u64>, HostFsError> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let c_path = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| HostFsError::Io("path contains NUL".into()))?;
            let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
            let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
            if result != 0 {
                return Err(HostFsError::Io(format!(
                    "could not query free space for {}",
                    path.display()
                )));
            }
            let available = (stats.f_bavail as u128 * stats.f_frsize as u128) as u64;
            Ok(Some(available))
        }
        #[cfg(windows)]
        {
            windows_impl::free_bytes(path)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Ok(None)
        }
    }

    fn available_memory(&self) -> Result<Option<u64>, HostFsError> {
        #[cfg(unix)]
        {
            let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
            let result = unsafe { libc::sysinfo(&mut info) };
            if result != 0 {
                return Ok(None);
            }
            let unit = info.mem_unit.max(1) as u128;
            Ok(Some((info.freeram as u128 * unit) as u64))
        }
        #[cfg(windows)]
        {
            windows_impl::available_memory()
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(None)
        }
    }

    fn atomic_write(&self, path: &Path, bytes: &[u8]) -> Result<(), HostFsError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                HostFsError::Io(format!("could not create {}: {error}", parent.display()))
            })?;
        }
        let temporary = unique_temp_sibling(path);
        let write_result = (|| -> Result<(), std::io::Error> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(HostFsError::Io(format!(
                "could not write {}: {error}",
                temporary.display()
            )));
        }
        let replace = self.atomic_replace(&temporary, path);
        if replace.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        replace
    }

    fn atomic_replace(&self, staged: &Path, target: &Path) -> Result<(), HostFsError> {
        #[cfg(not(windows))]
        {
            fs::rename(staged, target).map_err(|error| {
                HostFsError::Io(format!("could not replace {}: {error}", target.display()))
            })
        }
        #[cfg(windows)]
        {
            windows_impl::move_replace_retry(staged, target)
        }
    }

    fn advisory_lock(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Box<dyn HostLock>, HostFsError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                HostFsError::Io(format!("could not create {}: {error}", parent.display()))
            })?;
        }
        #[cfg(unix)]
        {
            unix_impl::advisory_lock(path, timeout)
        }
        #[cfg(windows)]
        {
            windows_impl::advisory_lock(path, timeout)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (path, timeout);
            Err(HostFsError::Unsupported(
                "advisory locking is not implemented on this host".into(),
            ))
        }
    }

    fn link_dir(&self, target: &Path, link: &Path) -> Result<DirLinkOutcome, HostFsError> {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                HostFsError::Io(format!("could not create {}: {error}", parent.display()))
            })?;
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).map_err(|error| {
                let message = format!(
                    "could not link {} -> {}: {error}",
                    link.display(),
                    target.display()
                );
                if error.kind() == std::io::ErrorKind::Unsupported
                    || matches!(error.raw_os_error(), Some(1 | 38 | 95))
                {
                    HostFsError::Unsupported(message)
                } else {
                    HostFsError::Io(message)
                }
            })?;
            Ok(DirLinkOutcome::Symlink)
        }
        #[cfg(windows)]
        {
            windows_impl::link_dir(target, link)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            Err(HostFsError::Unsupported(
                "directory links are not implemented on this host".into(),
            ))
        }
    }

    fn remove_link(&self, link: &Path) -> Result<(), HostFsError> {
        #[cfg(windows)]
        {
            windows_impl::remove_link(link)
        }
        #[cfg(not(windows))]
        {
            let metadata = fs::symlink_metadata(link).map_err(|error| {
                HostFsError::Io(format!("could not inspect {}: {error}", link.display()))
            })?;
            if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                return Err(HostFsError::Io(format!(
                    "{} is a real directory, not a link",
                    link.display()
                )));
            }
            fs::remove_file(link).map_err(|error| {
                HostFsError::Io(format!("could not remove {}: {error}", link.display()))
            })
        }
    }

    fn is_reparse(&self, path: &Path) -> bool {
        #[cfg(windows)]
        {
            windows_impl::is_reparse(path)
        }
        #[cfg(not(windows))]
        {
            fs::symlink_metadata(path)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
        }
    }

    fn same_path(&self, left: &Path, right: &Path) -> bool {
        #[cfg(windows)]
        {
            same_path_case_insensitive(left, right)
        }
        #[cfg(not(windows))]
        {
            same_path_exact(left, right)
        }
    }

    fn image_identity(&self, path: &Path) -> Result<ImageIdentity, HostFsError> {
        image_identity_from_path(path).map_err(HostFsError::from)
    }

    fn pe_identity(&self, path: &Path) -> Result<PeIdentity, HostFsError> {
        match self.image_identity(path)? {
            ImageIdentity::Pe(identity) => Ok(identity),
            ImageIdentity::Elf { .. } => Err(HostFsError::InvalidImage(format!(
                "{} is an ELF image, not a PE",
                path.display()
            ))),
        }
    }

    fn find_executable(&self, name: &str) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            windows_impl::find_executable(name)
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let candidate = Path::new(name);
            if candidate.components().count() > 1 || candidate.is_absolute() {
                let metadata = fs::metadata(candidate).ok()?;
                return (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                    .then(|| candidate.to_path_buf());
            }
            let path = std::env::var_os("PATH")?;
            for dir in std::env::split_paths(&path) {
                let full = dir.join(name);
                if let Ok(metadata) = fs::metadata(&full) {
                    if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
                        return Some(full);
                    }
                }
            }
            None
        }
    }
}

#[cfg(not(windows))]
fn same_path_exact(left: &Path, right: &Path) -> bool {
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(left) == canonical(right)
}

#[cfg(windows)]
fn same_path_case_insensitive(left: &Path, right: &Path) -> bool {
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let left = canonical(left);
    let right = canonical(right);
    let normalized = |path: &Path| {
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    normalized(&left) == normalized(&right)
}

/// Windows replace with bounded retries for sharing/lock violations.
#[cfg(windows)]
fn move_file_with_retry(staged: &Path, target: &Path) -> Result<(), HostFsError> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let from = wide(staged);
    let to = wide(target);
    let delays = [25_u64, 50, 100, 200, 300, 400, 500, 500];
    for delay in delays {
        let ok = unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let last_error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if !matches!(
            last_error,
            ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION
        ) {
            return Err(HostFsError::Io(format!(
                "could not replace {}: windows error {last_error}",
                target.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(delay));
    }
    Err(HostFsError::Locked(target.to_path_buf()))
}

/// Pure NTFS mount-point reparse layout and Windows path normalization. Compiled on Windows and
/// in tests on every host so the byte layout can be checked without a Windows runtime.
#[cfg(any(windows, test))]
mod junction_layout {
    pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    pub const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
    const SYMLINK_FLAG_RELATIVE: u32 = 1;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct JunctionNames {
        pub print_name: Vec<u16>,
        pub substitute_name: Vec<u16>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ParsedReparse {
        pub tag: u32,
        pub substitute_name: Vec<u16>,
        pub print_name: Vec<u16>,
        pub symlink_flags: Option<u32>,
    }

    fn is_separator(unit: u16) -> bool {
        unit == b'\\' as u16 || unit == b'/' as u16
    }

    fn is_drive_letter(unit: u16) -> bool {
        unit <= 0x7f && (unit as u8).is_ascii_alphabetic()
    }

    fn starts_with_ascii_case_insensitive(units: &[u16], prefix: &str) -> bool {
        if units.len() < prefix.len() {
            return false;
        }
        prefix.bytes().zip(units.iter()).all(|(expected, actual)| {
            *actual <= 0x7f && (*actual as u8).eq_ignore_ascii_case(&expected)
        })
    }

    fn push_ascii(units: &mut Vec<u16>, text: &str) {
        units.extend(text.bytes().map(u16::from));
    }

    fn normalize_components<'a>(
        parts: impl Iterator<Item = &'a [u16]>,
        allow_parent: bool,
    ) -> Result<Vec<Vec<u16>>, String> {
        let mut normalized: Vec<Vec<u16>> = Vec::new();
        for part in parts {
            if part.is_empty() {
                continue;
            }
            if part == [b'.' as u16] {
                continue;
            }
            if part == [b'.' as u16, b'.' as u16] {
                if normalized.is_empty() || (!allow_parent && normalized.len() <= 2) {
                    return Err("path contains a parent-directory component above its root".into());
                }
                normalized.pop();
                continue;
            }
            if part.contains(&(b':' as u16)) {
                return Err("path component contains a colon".into());
            }
            normalized.push(part.to_vec());
        }
        Ok(normalized)
    }

    fn names_for_print(print_name: Vec<u16>) -> Result<JunctionNames, String> {
        if print_name.is_empty() {
            return Err("path is empty".into());
        }
        if print_name.contains(&0) {
            return Err("path contains a NUL character".into());
        }
        let mut substitute_name = Vec::with_capacity(print_name.len() + 8);
        if print_name.len() >= 2 && print_name[0] == b'\\' as u16 && print_name[1] == b'\\' as u16 {
            push_ascii(&mut substitute_name, "\\??\\UNC\\");
            substitute_name.extend_from_slice(&print_name[2..]);
        } else if print_name.len() >= 3
            && is_drive_letter(print_name[0])
            && print_name[1] == b':' as u16
            && print_name[2] == b'\\' as u16
        {
            push_ascii(&mut substitute_name, "\\??\\");
            substitute_name.extend_from_slice(&print_name);
        } else {
            return Err("path must be an absolute drive path or a UNC path".into());
        }
        Ok(JunctionNames {
            print_name,
            substitute_name,
        })
    }

    fn normalize_drive_path(units: &[u16]) -> Result<JunctionNames, String> {
        if units.len() < 3
            || !is_drive_letter(units[0])
            || units[1] != b':' as u16
            || units[2] != b'\\' as u16
        {
            return Err("drive path must be absolute (use X:\\...)".into());
        }
        let parts = normalize_components(units[3..].split(|unit| *unit == b'\\' as u16), true)?;
        let mut print_name = Vec::new();
        print_name.extend_from_slice(&units[..3]);
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                print_name.push(b'\\' as u16);
            }
            print_name.extend_from_slice(part);
        }
        names_for_print(print_name)
    }

    fn normalize_unc_path(units: &[u16]) -> Result<JunctionNames, String> {
        if units.len() < 2 || units[0] != b'\\' as u16 || units[1] != b'\\' as u16 {
            return Err("UNC path must start with two backslashes".into());
        }
        let parts = normalize_components(units[2..].split(|unit| *unit == b'\\' as u16), false)?;
        if parts.len() < 2 {
            return Err("UNC path must name a server and a share".into());
        }
        let mut print_name = vec![b'\\' as u16, b'\\' as u16];
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                print_name.push(b'\\' as u16);
            }
            print_name.extend_from_slice(part);
        }
        names_for_print(print_name)
    }

    /// Normalize a Windows target to its absolute Win32 print name and NT `\\??\\` substitute
    /// name. Rejects NUL, relative paths, NT/device prefixes, verbatim non-drive/UNC paths and
    /// dot components that escape the root.
    pub fn normalize_junction_path(input: &[u16]) -> Result<JunctionNames, String> {
        if input.is_empty() {
            return Err("path is empty".into());
        }
        if input.contains(&0) {
            return Err("path contains a NUL character".into());
        }
        let units: Vec<u16> = input
            .iter()
            .map(|unit| {
                if is_separator(*unit) {
                    b'\\' as u16
                } else {
                    *unit
                }
            })
            .collect();
        if starts_with_ascii_case_insensitive(&units, "\\??\\") {
            return Err(
                "path uses the NT namespace prefix \\??\\; pass an ordinary Windows path".into(),
            );
        }
        if starts_with_ascii_case_insensitive(&units, "\\\\.\\") {
            return Err("device paths (\\\\.\\) are not supported as junction targets".into());
        }
        if starts_with_ascii_case_insensitive(&units, "\\\\?\\") {
            let rest = &units[4..];
            if starts_with_ascii_case_insensitive(rest, "UNC\\") {
                let tail = &rest[4..];
                if tail.is_empty() {
                    return Err("UNC verbatim path has no server or share".into());
                }
                let mut unc = vec![b'\\' as u16, b'\\' as u16];
                unc.extend_from_slice(tail);
                return normalize_unc_path(&unc);
            }
            if rest.len() >= 3
                && is_drive_letter(rest[0])
                && rest[1] == b':' as u16
                && rest[2] == b'\\' as u16
            {
                return normalize_drive_path(rest);
            }
            return Err("verbatim path must name a drive or UNC path".into());
        }
        if units.len() >= 2 && units[0] == b'\\' as u16 && units[1] == b'\\' as u16 {
            return normalize_unc_path(&units);
        }
        if units.len() >= 2 && is_drive_letter(units[0]) && units[1] == b':' as u16 {
            return normalize_drive_path(&units);
        }
        Err("path must be an absolute drive path or a UNC path".into())
    }

    /// Build the `REPARSE_DATA_BUFFER` for an `IO_REPARSE_TAG_MOUNT_POINT` junction.
    ///
    /// Lengths exclude the two UTF-16 NUL terminators; `PrintNameOffset` is the substitute length
    /// plus that terminator, and `ReparseDataLength` counts the four offset/length fields and both
    /// terminators in addition to the names.
    pub fn build_mount_point_reparse_buffer(names: &JunctionNames) -> Result<Vec<u8>, String> {
        if names.print_name.is_empty() || names.substitute_name.is_empty() {
            return Err("junction name is empty".into());
        }
        if names.print_name.contains(&0) || names.substitute_name.contains(&0) {
            return Err("junction name contains a NUL character".into());
        }
        if !starts_with_ascii_case_insensitive(&names.substitute_name, "\\??\\") {
            return Err("junction substitute name must start with \\??\\".into());
        }
        let substitute_bytes = names
            .substitute_name
            .len()
            .checked_mul(2)
            .ok_or_else(|| "junction substitute name length overflow".to_string())?;
        let print_bytes = names
            .print_name
            .len()
            .checked_mul(2)
            .ok_or_else(|| "junction print name length overflow".to_string())?;
        let print_offset = substitute_bytes
            .checked_add(2)
            .ok_or_else(|| "junction print name offset overflow".to_string())?;
        if substitute_bytes > u16::MAX as usize
            || print_bytes > u16::MAX as usize
            || print_offset > u16::MAX as usize
        {
            return Err("junction name length exceeds the 16-bit reparse field".into());
        }
        let data_length = 8usize
            .checked_add(substitute_bytes)
            .and_then(|value| value.checked_add(2))
            .and_then(|value| value.checked_add(print_bytes))
            .and_then(|value| value.checked_add(2))
            .ok_or_else(|| "junction reparse data length overflow".to_string())?;
        let total = 8usize
            .checked_add(data_length)
            .ok_or_else(|| "junction reparse buffer length overflow".to_string())?;
        if data_length > u16::MAX as usize || total > MAXIMUM_REPARSE_DATA_BUFFER_SIZE {
            return Err(format!(
                "junction target {} is too long for an NTFS reparse point ({} bytes, maximum {MAXIMUM_REPARSE_DATA_BUFFER_SIZE})",
                String::from_utf16_lossy(&names.print_name),
                total
            ));
        }
        if total % 4 != 0 {
            return Err(format!(
                "junction reparse buffer length {total} is not a multiple of four bytes"
            ));
        }
        let mut buffer = Vec::with_capacity(total);
        buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buffer.extend_from_slice(&(data_length as u16).to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&(substitute_bytes as u16).to_le_bytes());
        buffer.extend_from_slice(&(print_offset as u16).to_le_bytes());
        buffer.extend_from_slice(&(print_bytes as u16).to_le_bytes());
        for unit in &names.substitute_name {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        for unit in &names.print_name {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        debug_assert_eq!(buffer.len(), total);
        Ok(buffer)
    }

    fn decode_utf16(bytes: &[u8]) -> Vec<u16> {
        let mut units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        units
    }

    /// Parse a mount-point or symbolic-link reparse buffer returned by `FSCTL_GET_REPARSE_POINT`.
    pub fn parse_reparse_record(data: &[u8]) -> Result<ParsedReparse, String> {
        if data.len() < 8 {
            return Err("reparse buffer is shorter than the common header".into());
        }
        let tag = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let data_length = u16::from_le_bytes([data[4], data[5]]) as usize;
        if data_length < 8 {
            return Err("reparse data length is shorter than the mount-point header".into());
        }
        let end = 8usize
            .checked_add(data_length)
            .ok_or_else(|| "reparse data length overflow".to_string())?;
        if end > data.len() {
            return Err("reparse data length exceeds the returned buffer".into());
        }
        let (path_start, symlink_flags) = match tag {
            IO_REPARSE_TAG_MOUNT_POINT => (16usize, None),
            IO_REPARSE_TAG_SYMLINK => {
                if data.len() < 20 || data_length < 12 {
                    return Err("symbolic-link reparse buffer is truncated".into());
                }
                let flags = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
                (20usize, Some(flags))
            }
            other => return Err(format!("unsupported reparse tag 0x{other:08X}")),
        };
        if path_start > end {
            return Err("reparse buffer is truncated before PathBuffer".into());
        }
        let read_offset = |position: usize| -> usize {
            u16::from_le_bytes([data[position], data[position + 1]]) as usize
        };
        let substitute_offset = read_offset(8);
        let substitute_length = read_offset(10);
        let print_offset = read_offset(12);
        let print_length = read_offset(14);
        if substitute_offset % 2 != 0
            || substitute_length % 2 != 0
            || print_offset % 2 != 0
            || print_length % 2 != 0
        {
            return Err("reparse name offsets and lengths must be even".into());
        }
        let substitute_end = path_start
            .checked_add(substitute_offset)
            .and_then(|value| value.checked_add(substitute_length))
            .ok_or_else(|| "reparse substitute name offset overflow".to_string())?;
        let print_end = path_start
            .checked_add(print_offset)
            .and_then(|value| value.checked_add(print_length))
            .ok_or_else(|| "reparse print name offset overflow".to_string())?;
        if substitute_end > end || print_end > end {
            return Err("reparse name extends past the buffer".into());
        }
        let substitute_start = path_start + substitute_offset;
        let print_start = path_start + print_offset;
        Ok(ParsedReparse {
            tag,
            substitute_name: decode_utf16(&data[substitute_start..substitute_end]),
            print_name: decode_utf16(&data[print_start..print_end]),
            symlink_flags,
        })
    }

    /// Convert a reparse substitute name to its Win32 display path.
    pub fn display_target(parsed: &ParsedReparse) -> Vec<u16> {
        let relative = parsed.tag == IO_REPARSE_TAG_SYMLINK
            && parsed
                .symlink_flags
                .is_some_and(|flags| flags & SYMLINK_FLAG_RELATIVE != 0);
        if relative {
            return parsed.substitute_name.clone();
        }
        if starts_with_ascii_case_insensitive(&parsed.substitute_name, "\\??\\UNC\\") {
            let mut target = vec![b'\\' as u16, b'\\' as u16];
            target.extend_from_slice(&parsed.substitute_name[8..]);
            return target;
        }
        if starts_with_ascii_case_insensitive(&parsed.substitute_name, "\\??\\") {
            return parsed.substitute_name[4..].to_vec();
        }
        parsed.substitute_name.clone()
    }

    pub fn normalize_for_comparison(units: &[u16]) -> String {
        let mut text = String::from_utf16_lossy(units)
            .replace('/', "\\")
            .to_lowercase();
        if text.starts_with("\\\\") {
            while text.len() > 2 && text.ends_with('\\') {
                text.pop();
            }
        } else {
            while text.len() > 3 && text.ends_with('\\') {
                text.pop();
            }
        }
        text
    }

    pub fn same_normalized_path(left: &[u16], right: &[u16]) -> bool {
        normalize_for_comparison(left) == normalize_for_comparison(right)
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::junction_layout::{
        build_mount_point_reparse_buffer, display_target, normalize_junction_path,
        parse_reparse_record, same_normalized_path, JunctionNames, IO_REPARSE_TAG_MOUNT_POINT,
        IO_REPARSE_TAG_SYMLINK, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
    };
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        fn GetFullPathNameW(
            file_name: *const u16,
            buffer_length: u32,
            buffer: *mut u16,
            file_part: *mut *mut u16,
        ) -> u32;
        fn CreateDirectoryW(path: *const u16, security: *mut u8) -> i32;
        fn CreateFileW(
            path: *const u16,
            access: u32,
            share: u32,
            security: *mut u8,
            creation: u32,
            flags: u32,
            template: *mut u8,
        ) -> isize;
        fn DeviceIoControl(
            device: isize,
            code: u32,
            input: *mut u8,
            input_size: u32,
            output: *mut u8,
            output_size: u32,
            returned: *mut u32,
            overlapped: *mut u8,
        ) -> i32;
        fn CloseHandle(handle: isize) -> i32;
        fn GetFileAttributesW(path: *const u16) -> u32;
        fn GetFileInformationByHandleEx(
            handle: isize,
            info_class: u32,
            buffer: *mut u8,
            buffer_size: u32,
        ) -> i32;
        fn RemoveDirectoryW(path: *const u16) -> i32;
        fn DeleteFileW(path: *const u16) -> i32;
        fn LockFileEx(
            file: isize,
            flags: u32,
            reserved: u32,
            locks_low: u32,
            locks_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            file: isize,
            reserved: u32,
            locks_low: u32,
            locks_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page: u64,
        avail_page: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: isize,
    }

    #[repr(C)]
    struct FileAttributeTagInfo {
        attributes: u32,
        reparse_tag: u32,
    }

    struct OwnedHandle(isize);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && self.0 != 0 {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const OPEN_ALWAYS: u32 = 4;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const FILE_SHARE_DELETE: u32 = 4;
    const FILE_ATTRIBUTE_TAG_INFO: u32 = 9;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
    const SYMLINK_FLAG_RELATIVE: u32 = 1;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
    const INVALID_HANDLE_VALUE: isize = -1;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_INVALID_FUNCTION: u32 = 1;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_SHARING_VIOLATION: u32 = 32;
    const ERROR_NOT_SUPPORTED: u32 = 50;
    const ERROR_INVALID_NAME: u32 = 123;
    const ERROR_DIR_NOT_EMPTY: u32 = 145;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
    const ERROR_DIRECTORY: u32 = 267;
    const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
    const ERROR_INVALID_REPARSE_DATA: u32 = 4392;
    const ERROR_INVALID_PARAMETER: u32 = 87;

    fn last_error_code() -> u32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
    }

    fn error_name(code: u32) -> &'static str {
        match code {
            ERROR_INVALID_FUNCTION => "ERROR_INVALID_FUNCTION",
            ERROR_FILE_NOT_FOUND => "ERROR_FILE_NOT_FOUND",
            ERROR_PATH_NOT_FOUND => "ERROR_PATH_NOT_FOUND",
            ERROR_ACCESS_DENIED => "ERROR_ACCESS_DENIED",
            ERROR_SHARING_VIOLATION => "ERROR_SHARING_VIOLATION",
            ERROR_NOT_SUPPORTED => "ERROR_NOT_SUPPORTED",
            ERROR_INVALID_NAME => "ERROR_INVALID_NAME",
            ERROR_DIRECTORY => "ERROR_DIRECTORY",
            ERROR_DIR_NOT_EMPTY => "ERROR_DIR_NOT_EMPTY",
            ERROR_ALREADY_EXISTS => "ERROR_ALREADY_EXISTS",
            ERROR_FILENAME_EXCED_RANGE => "ERROR_FILENAME_EXCED_RANGE",
            ERROR_PRIVILEGE_NOT_HELD => "ERROR_PRIVILEGE_NOT_HELD",
            ERROR_INVALID_REPARSE_DATA => "ERROR_INVALID_REPARSE_DATA",
            ERROR_INVALID_PARAMETER => "ERROR_INVALID_PARAMETER",
            _ => "",
        }
    }

    fn format_windows_error(code: u32) -> String {
        let name = error_name(code);
        if name.is_empty() {
            format!("windows error {code}")
        } else {
            format!("windows error {code} ({name})")
        }
    }

    fn windows_error(operation: &str, path: &Path, code: u32) -> HostFsError {
        HostFsError::Io(format!(
            "{operation} {}: {}",
            path.display(),
            format_windows_error(code)
        ))
    }

    fn wide_units(path: &Path) -> Result<Vec<u16>, HostFsError> {
        let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(HostFsError::Io(format!(
                "path {} contains a NUL character",
                path.display()
            )));
        }
        for unit in &mut units {
            if *unit == b'/' as u16 {
                *unit = b'\\' as u16;
            }
        }
        Ok(units)
    }

    fn wide(path: &Path) -> Result<Vec<u16>, HostFsError> {
        let mut units = wide_units(path)?;
        units.push(0);
        Ok(units)
    }

    fn wide_owned(units: &[u16]) -> Vec<u16> {
        let mut out = Vec::with_capacity(units.len() + 1);
        out.extend_from_slice(units);
        out.push(0);
        out
    }

    fn full_path_wide(path: &Path) -> Result<Vec<u16>, HostFsError> {
        let input = wide(path)?;
        let mut capacity = 512usize.max(input.len().saturating_mul(2));
        loop {
            let mut buffer = vec![0_u16; capacity];
            let length = unsafe {
                GetFullPathNameW(
                    input.as_ptr(),
                    capacity.min(u32::MAX as usize) as u32,
                    buffer.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            } as usize;
            if length == 0 {
                let code = last_error_code();
                return Err(windows_error(
                    "could not resolve the absolute path of",
                    path,
                    code,
                ));
            }
            if length < capacity {
                buffer.truncate(length);
                while buffer.last() == Some(&0) {
                    buffer.pop();
                }
                return Ok(buffer);
            }
            if length > 65536 {
                return Err(HostFsError::Io(format!(
                    "could not resolve the absolute path of {}: path is too long",
                    path.display()
                )));
            }
            capacity = length.max(capacity.saturating_mul(2));
        }
    }

    fn prepare_junction_target(target: &Path) -> Result<(JunctionNames, Vec<u8>), HostFsError> {
        let resolved = full_path_wide(target)?;
        let names = normalize_junction_path(&resolved).map_err(|error| {
            HostFsError::Io(format!(
                "invalid junction target {}: {error}",
                target.display()
            ))
        })?;
        let attribute_path = wide_owned(&names.print_name);
        let attributes = unsafe { GetFileAttributesW(attribute_path.as_ptr()) };
        if attributes == u32::MAX {
            let code = last_error_code();
            return Err(windows_error(
                "junction target is not accessible",
                target,
                code,
            ));
        }
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(HostFsError::Io(format!(
                "junction target {} is not a directory",
                target.display()
            )));
        }
        let buffer = build_mount_point_reparse_buffer(&names).map_err(|error| {
            HostFsError::Io(format!(
                "could not build junction reparse data for {}: {error}",
                target.display()
            ))
        })?;
        Ok((names, buffer))
    }

    pub(super) fn inspect_path_entry(path: &Path) -> Result<PathEntryKind, HostFsError> {
        let wide_path = wide(path)?;
        let handle = unsafe {
            CreateFileW(
                wide_path.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let code = last_error_code();
            if code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND {
                return Ok(PathEntryKind::Absent);
            }
            return Err(windows_error("could not open directory entry", path, code));
        }
        let handle = OwnedHandle(handle);
        let mut info = FileAttributeTagInfo {
            attributes: 0,
            reparse_tag: 0,
        };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FILE_ATTRIBUTE_TAG_INFO,
                (&mut info as *mut FileAttributeTagInfo).cast::<u8>(),
                std::mem::size_of::<FileAttributeTagInfo>() as u32,
            )
        };
        if ok == 0 {
            let code = last_error_code();
            return Err(windows_error("could not read attributes for", path, code));
        }
        if info.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(if info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                PathEntryKind::Directory
            } else {
                PathEntryKind::File
            });
        }
        if info.reparse_tag != IO_REPARSE_TAG_MOUNT_POINT
            && info.reparse_tag != IO_REPARSE_TAG_SYMLINK
        {
            return Ok(PathEntryKind::OtherReparse {
                tag: info.reparse_tag,
            });
        }
        let mut buffer = vec![0_u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE];
        let mut returned = 0_u32;
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_GET_REPARSE_POINT,
                std::ptr::null_mut(),
                0,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = last_error_code();
            return Err(windows_error(
                "could not query reparse point data for",
                path,
                code,
            ));
        }
        let returned = returned as usize;
        if returned > buffer.len() {
            return Err(HostFsError::Io(format!(
                "reparse point query for {} returned {returned} bytes, larger than the {} byte buffer",
                path.display(),
                buffer.len()
            )));
        }
        let parsed = parse_reparse_record(&buffer[..returned]).map_err(|error| {
            HostFsError::Io(format!(
                "could not parse reparse point data for {}: {error}",
                path.display()
            ))
        })?;
        let target_units = display_target(&parsed);
        let target = PathBuf::from(OsString::from_wide(&target_units));
        if parsed.tag == IO_REPARSE_TAG_MOUNT_POINT {
            Ok(PathEntryKind::Junction { target })
        } else {
            let relative = parsed
                .symlink_flags
                .is_some_and(|flags| flags & SYMLINK_FLAG_RELATIVE != 0);
            Ok(PathEntryKind::Symlink {
                target,
                relative,
                directory: info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
            })
        }
    }

    fn remove_directory_link(link: &Path, kind: &str) -> Result<(), HostFsError> {
        let wide_link = wide(link)?;
        let ok = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
        if ok == 0 {
            let code = last_error_code();
            return Err(windows_error(
                &format!("could not remove {kind}"),
                link,
                code,
            ));
        }
        Ok(())
    }

    fn remove_file_link(link: &Path) -> Result<(), HostFsError> {
        let wide_link = wide(link)?;
        let ok = unsafe { DeleteFileW(wide_link.as_ptr()) };
        if ok == 0 {
            let code = last_error_code();
            return Err(windows_error("could not remove symbolic link", link, code));
        }
        Ok(())
    }

    pub(super) fn remove_link(link: &Path) -> Result<(), HostFsError> {
        match inspect_path_entry(link)? {
            PathEntryKind::Junction { .. } => remove_directory_link(link, "junction"),
            PathEntryKind::Symlink { directory, .. } => {
                if directory {
                    remove_directory_link(link, "symbolic link")
                } else {
                    remove_file_link(link)
                }
            }
            PathEntryKind::OtherReparse { tag } => Err(HostFsError::Io(format!(
                "{} is a reparse point (tag 0x{tag:08X}), not a junction or symbolic link; refusing to remove it",
                link.display()
            ))),
            PathEntryKind::Directory => Err(HostFsError::Io(format!(
                "{} is a real directory, not a link",
                link.display()
            ))),
            PathEntryKind::File => Err(HostFsError::Io(format!(
                "{} is a real file, not a link",
                link.display()
            ))),
            PathEntryKind::Absent => Err(HostFsError::Io(format!(
                "could not inspect {}: {}",
                link.display(),
                format_windows_error(ERROR_FILE_NOT_FOUND)
            ))),
            PathEntryKind::Other => Err(HostFsError::Io(format!(
                "{} is not a junction or symbolic link",
                link.display()
            ))),
        }
    }

    pub(super) fn remove_empty_directory(path: &Path) -> Result<(), HostFsError> {
        let wide_path = wide(path)?;
        let ok = unsafe { RemoveDirectoryW(wide_path.as_ptr()) };
        if ok == 0 {
            let code = last_error_code();
            return Err(windows_error(
                "could not remove empty directory",
                path,
                code,
            ));
        }
        Ok(())
    }

    pub(super) fn is_reparse(path: &Path) -> bool {
        inspect_path_entry(path)
            .map(|kind| kind.is_reparse())
            .unwrap_or(false)
    }

    pub(super) fn link_dir(target: &Path, link: &Path) -> Result<DirLinkOutcome, HostFsError> {
        let (names, buffer) = prepare_junction_target(target)?;
        match inspect_path_entry(link)? {
            PathEntryKind::Absent => {}
            PathEntryKind::Junction {
                target: existing_target,
            } => {
                let existing_units = wide_units(&existing_target)?;
                if same_normalized_path(&existing_units, &names.print_name) {
                    return Ok(DirLinkOutcome::Junction);
                }
                remove_link(link).map_err(|error| {
                    HostFsError::Io(format!(
                        "could not replace existing junction {} -> {} with a link to {}: {error}",
                        link.display(),
                        existing_target.display(),
                        target.display()
                    ))
                })?;
            }
            PathEntryKind::Symlink {
                target: existing_target,
                relative,
                ..
            } => {
                let existing_units = if relative {
                    let base = link
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."));
                    full_path_wide(&base.join(&existing_target))
                        .unwrap_or_else(|_| wide_units(&existing_target).unwrap_or_default())
                } else {
                    wide_units(&existing_target)?
                };
                if same_normalized_path(&existing_units, &names.print_name) {
                    return Ok(DirLinkOutcome::Symlink);
                }
                remove_link(link).map_err(|error| {
                    HostFsError::Io(format!(
                        "could not replace existing symbolic link {} -> {} with a link to {}: {error}",
                        link.display(),
                        existing_target.display(),
                        target.display()
                    ))
                })?;
            }
            PathEntryKind::Directory => {
                let mut entries = fs::read_dir(link).map_err(|error| {
                    HostFsError::Io(format!(
                        "could not inspect existing directory {}: {error}",
                        link.display()
                    ))
                })?;
                if entries.next().is_some() {
                    return Err(HostFsError::Io(format!(
                        "{} is an existing non-empty directory, not a junction; move it aside before linking to {}",
                        link.display(),
                        target.display()
                    )));
                }
                remove_empty_directory(link)?;
            }
            PathEntryKind::File => {
                return Err(HostFsError::Io(format!(
                    "{} is an existing file, not a directory link; move it aside before linking to {}",
                    link.display(),
                    target.display()
                )));
            }
            PathEntryKind::OtherReparse { tag } => {
                return Err(HostFsError::Io(format!(
                    "{} is an unsupported reparse point (tag 0x{tag:08X}); move it aside before linking to {}",
                    link.display(),
                    target.display()
                )));
            }
            PathEntryKind::Other => {
                return Err(HostFsError::Io(format!(
                    "{} is an unsupported filesystem entry; move it aside before linking to {}",
                    link.display(),
                    target.display()
                )));
            }
        }
        let wide_link = wide(link)?;
        let created = unsafe { CreateDirectoryW(wide_link.as_ptr(), std::ptr::null_mut()) };
        if created == 0 {
            let code = last_error_code();
            return Err(windows_error(
                "could not create junction directory",
                link,
                code,
            ));
        }
        let handle = unsafe {
            CreateFileW(
                wide_link.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let code = last_error_code();
            let removed = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
            let cleanup = if removed == 0 {
                Some(last_error_code())
            } else {
                None
            };
            let mut message = format!(
                "could not open junction directory {} for reparse point: {}",
                link.display(),
                format_windows_error(code)
            );
            if let Some(code) = cleanup {
                message.push_str(&format!(
                    "; cleanup RemoveDirectoryW failed: {}",
                    format_windows_error(code)
                ));
            }
            if code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED {
                return Err(HostFsError::Unsupported(message));
            }
            return Err(HostFsError::Io(message));
        }
        let mut returned = 0_u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr() as *mut u8,
                buffer.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = last_error_code();
            unsafe {
                CloseHandle(handle);
            }
            let removed = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
            let cleanup = if removed == 0 {
                Some(last_error_code())
            } else {
                None
            };
            let mut message = format!(
                "could not set junction reparse point on {}: {}",
                link.display(),
                format_windows_error(code)
            );
            if let Some(code) = cleanup {
                message.push_str(&format!(
                    "; cleanup RemoveDirectoryW failed: {}",
                    format_windows_error(code)
                ));
            }
            if code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED {
                return Err(HostFsError::Unsupported(message));
            }
            return Err(HostFsError::Io(message));
        }
        unsafe {
            CloseHandle(handle);
        }
        Ok(DirLinkOutcome::Junction)
    }

    pub(super) fn free_bytes(path: &Path) -> Result<Option<u64>, HostFsError> {
        let wide_path = wide(path)?;
        let mut available = 0_u64;
        let mut total = 0_u64;
        let mut free = 0_u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide_path.as_ptr(), &mut available, &mut total, &mut free)
        };
        if ok == 0 {
            let code = last_error_code();
            return Err(windows_error("could not query free space for", path, code));
        }
        Ok(Some(available))
    }

    pub(super) fn available_memory() -> Result<Option<u64>, HostFsError> {
        let mut status = MemoryStatusEx {
            length: std::mem::size_of::<MemoryStatusEx>() as u32,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page: 0,
            avail_page: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended: 0,
        };
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        if ok == 0 {
            return Ok(None);
        }
        Ok(Some(status.avail_phys))
    }

    pub(super) fn move_replace_retry(staged: &Path, target: &Path) -> Result<(), HostFsError> {
        super::move_file_with_retry(staged, target)
    }

    struct WindowsLock {
        handle: isize,
    }

    impl HostLock for WindowsLock {
        fn release(&mut self) {
            if self.handle != 0 && self.handle != INVALID_HANDLE_VALUE {
                let mut overlapped = Overlapped::default();
                unsafe {
                    UnlockFileEx(self.handle, 0, 1, 0, &mut overlapped);
                    CloseHandle(self.handle);
                }
                self.handle = INVALID_HANDLE_VALUE;
            }
        }
    }

    impl Drop for WindowsLock {
        fn drop(&mut self) {
            self.release();
        }
    }

    pub(super) fn advisory_lock(
        path: &Path,
        timeout: Duration,
    ) -> Result<Box<dyn HostLock>, HostFsError> {
        let wide_path = wide(path)?;
        let handle = unsafe {
            CreateFileW(
                wide_path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null_mut(),
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let code = last_error_code();
            return Err(windows_error("could not open lock file", path, code));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let mut overlapped = Overlapped::default();
            let ok = unsafe {
                LockFileEx(
                    handle,
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if ok != 0 {
                return Ok(Box::new(WindowsLock { handle }));
            }
            if Instant::now() >= deadline {
                unsafe {
                    CloseHandle(handle);
                }
                return Err(HostFsError::TimedOut(path.to_path_buf()));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn find_executable(name: &str) -> Option<PathBuf> {
        let candidate = Path::new(name);
        let path_ext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let has_extension = candidate.extension().is_some();
        let mut names = Vec::new();
        if has_extension {
            names.push(name.to_string());
        } else {
            for extension in path_ext.split(';').filter(|value| !value.is_empty()) {
                names.push(format!("{name}{extension}"));
            }
        }
        if candidate.components().count() > 1 || candidate.is_absolute() {
            return names
                .into_iter()
                .map(PathBuf::from)
                .find(|path| path.is_file());
        }
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            for file_name in &names {
                let full = dir.join(file_name);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
        None
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::os::unix::io::AsRawFd;

    struct UnixLock {
        file: fs::File,
    }

    impl HostLock for UnixLock {
        fn release(&mut self) {
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }

    impl Drop for UnixLock {
        fn drop(&mut self) {
            self.release();
        }
    }

    pub(super) fn advisory_lock(
        path: &Path,
        timeout: Duration,
    ) -> Result<Box<dyn HostLock>, HostFsError> {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| HostFsError::Io("lock path contains NUL".into()))?;
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(HostFsError::Io(format!(
                "could not open lock file {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fd is a valid newly opened descriptor transferred into File exactly once.
        let file = unsafe { <fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
        let deadline = Instant::now() + timeout;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Box::new(UnixLock { file }));
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(HostFsError::Io(format!(
                    "could not lock {}: {error}",
                    path.display()
                )));
            }
            if Instant::now() >= deadline {
                return Err(HostFsError::TimedOut(path.to_path_buf()));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-platform-fs-{}-{tag}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn archive_validation_covers_windows_rules() {
        let empty = BTreeSet::new();
        assert!(
            validate_archive_entry("mods/日本語/über.bin", &empty, ArchiveEntryKind::File).is_ok()
        );
        assert_eq!(
            validate_archive_entry("mods\\x.bin", &empty, ArchiveEntryKind::File),
            Err(PathReject::Backslash)
        );
        assert_eq!(
            validate_archive_entry("mods/CON.txt", &empty, ArchiveEntryKind::File),
            Err(PathReject::ReservedName)
        );
        assert_eq!(
            validate_archive_entry("mods/file.bin.", &empty, ArchiveEntryKind::File),
            Err(PathReject::TrailingDotOrSpace)
        );
        let mut existing = BTreeSet::new();
        existing.insert("Mods/Über.bin".to_string());
        assert_eq!(
            validate_archive_entry("mods/über.bin", &existing, ArchiveEntryKind::File),
            Err(PathReject::CaseCollision)
        );
        assert_eq!(
            validate_archive_entry("mods/link", &empty, ArchiveEntryKind::Symlink),
            Err(PathReject::ReparsePoint)
        );
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temporary() {
        let root = temp_dir("atomic");
        let host = SystemHostFs;
        let target = root.join("state.json");
        host.atomic_write(&target, b"one").unwrap();
        host.atomic_write(&target, b"two").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"two");
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn advisory_lock_times_out_until_released() {
        let root = temp_dir("lock");
        let host = SystemHostFs;
        let lock_path = root.join("install.lock");
        let mut first = host
            .advisory_lock(&lock_path, Duration::from_millis(100))
            .unwrap();
        let second = host.advisory_lock(&lock_path, Duration::from_millis(50));
        assert!(matches!(second, Err(HostFsError::TimedOut(_))));
        first.release();
        let third = host
            .advisory_lock(&lock_path, Duration::from_millis(200))
            .unwrap();
        drop(third);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn symlink_link_and_remove_do_not_touch_target() {
        let root = temp_dir("link");
        let host = SystemHostFs;
        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("file"), b"data").unwrap();
        let link = root.join("link");
        assert_eq!(
            host.link_dir(&target, &link).unwrap(),
            DirLinkOutcome::Symlink
        );
        assert!(host.is_reparse(&link));
        assert!(host.same_path(&link.join("file"), &target.join("file")));
        host.remove_link(&link).unwrap();
        assert!(target.join("file").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn relative_directory_link_survives_the_publish_rename() {
        let root = temp_dir("relative-link");
        let staging = root.join("staging");
        let target = staging.join("dlc").join("ID").join("romfs");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("file"), b"data").unwrap();
        let link = staging.join("romfs");
        link_relative_dir(Path::new("dlc/ID/romfs"), &link).unwrap();
        let published = root.join("published");
        fs::rename(&staging, &published).unwrap();
        assert_eq!(
            fs::read(published.join("romfs").join("file")).unwrap(),
            b"data"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn relative_directory_link_resolves_to_an_absolute_junction() {
        let root = temp_dir("relative-junction");
        let staging = root.join("staging");
        let target = staging.join("dlc").join("ID").join("romfs");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("file"), b"data").unwrap();
        let link = staging.join("romfs");
        let outcome = link_relative_dir(Path::new("dlc/ID/romfs"), &link).unwrap();
        assert_eq!(outcome, DirLinkOutcome::Junction);
        assert!(inspect_path_entry(&link).unwrap().is_link());
        assert_eq!(fs::read(link.join("file")).unwrap(), b"data");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pe_and_free_space_queries() {
        let host = SystemHostFs;
        assert!(host.free_bytes(Path::new(".")).unwrap().is_some());
        assert!(host.available_memory().unwrap().is_some());
        assert!(HostFs::image_identity(&host, Path::new("/bin/sh")).is_ok());
    }

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn wide_bytes(units: &[u16]) -> Vec<u8> {
        units
            .iter()
            .flat_map(|unit| unit.to_le_bytes())
            .collect::<Vec<u8>>()
    }

    #[test]
    fn junction_reparse_buffer_matches_the_mount_point_layout() {
        let names =
            junction_layout::normalize_junction_path(&utf16("C:\\X2\\nup_dump\\base\\exefs"))
                .unwrap();
        assert_eq!(
            String::from_utf16(&names.print_name).unwrap(),
            "C:\\X2\\nup_dump\\base\\exefs"
        );
        assert_eq!(
            String::from_utf16(&names.substitute_name).unwrap(),
            "\\??\\C:\\X2\\nup_dump\\base\\exefs"
        );
        let buffer = junction_layout::build_mount_point_reparse_buffer(&names).unwrap();
        let substitute_bytes = names.substitute_name.len() * 2;
        let print_bytes = names.print_name.len() * 2;
        let expected_data = 8 + substitute_bytes + 2 + print_bytes + 2;
        assert_eq!(
            u32::from_le_bytes(buffer[0..4].try_into().unwrap()),
            junction_layout::IO_REPARSE_TAG_MOUNT_POINT
        );
        assert_eq!(
            u16::from_le_bytes(buffer[4..6].try_into().unwrap()) as usize,
            expected_data
        );
        assert_eq!(u16::from_le_bytes(buffer[6..8].try_into().unwrap()), 0);
        assert_eq!(
            u16::from_le_bytes(buffer[8..10].try_into().unwrap()) as usize,
            0,
            "SubstituteNameOffset starts at PathBuffer byte 0"
        );
        assert_eq!(
            u16::from_le_bytes(buffer[10..12].try_into().unwrap()) as usize,
            substitute_bytes,
            "SubstituteNameLength excludes its UTF-16 NUL terminator"
        );
        assert_eq!(
            u16::from_le_bytes(buffer[12..14].try_into().unwrap()) as usize,
            substitute_bytes + 2,
            "PrintNameOffset starts directly after the substitute NUL terminator"
        );
        assert_eq!(
            u16::from_le_bytes(buffer[14..16].try_into().unwrap()) as usize,
            print_bytes,
            "PrintNameLength excludes its UTF-16 NUL terminator"
        );
        assert_eq!(buffer.len(), 8 + expected_data);
        assert_eq!(buffer.len() % 4, 0);
        let path = &buffer[16..];
        assert_eq!(
            &path[..substitute_bytes],
            wide_bytes(&names.substitute_name)
        );
        assert_eq!(&path[substitute_bytes..substitute_bytes + 2], [0, 0]);
        assert_eq!(
            &path[substitute_bytes + 2..substitute_bytes + 2 + print_bytes],
            wide_bytes(&names.print_name)
        );
        assert_eq!(&path[substitute_bytes + 2 + print_bytes..], [0, 0]);

        let parsed = junction_layout::parse_reparse_record(&buffer).unwrap();
        assert_eq!(parsed.tag, junction_layout::IO_REPARSE_TAG_MOUNT_POINT);
        assert_eq!(parsed.substitute_name, names.substitute_name);
        assert_eq!(parsed.print_name, names.print_name);
        assert_eq!(
            String::from_utf16(&junction_layout::display_target(&parsed)).unwrap(),
            "C:\\X2\\nup_dump\\base\\exefs"
        );
    }

    #[test]
    fn junction_target_normalization_handles_windows_path_forms() {
        let normalized = |input: &str| {
            let names = junction_layout::normalize_junction_path(&utf16(input)).unwrap();
            (
                String::from_utf16(&names.print_name).unwrap(),
                String::from_utf16(&names.substitute_name).unwrap(),
            )
        };
        let expected = (
            "C:\\X2\\nup_dump\\base\\exefs".to_string(),
            "\\??\\C:\\X2\\nup_dump\\base\\exefs".to_string(),
        );
        assert_eq!(normalized("C:/X2//nup_dump/base/exefs/"), expected);
        assert_eq!(normalized("\\\\?\\C:\\X2\\nup_dump\\base\\exefs"), expected);
        assert_eq!(
            normalized("C:\\X2\\.\\scratch\\..\\nup_dump\\base\\exefs"),
            expected
        );
        assert_eq!(
            normalized("C:\\X2\\日本語\\exefs"),
            (
                "C:\\X2\\日本語\\exefs".to_string(),
                "\\??\\C:\\X2\\日本語\\exefs".to_string()
            )
        );
        assert_eq!(
            normalized("C:\\"),
            ("C:\\".to_string(), "\\??\\C:\\".to_string())
        );
        let unc_expected = (
            "\\\\server\\share\\dir".to_string(),
            "\\??\\UNC\\server\\share\\dir".to_string(),
        );
        assert_eq!(normalized("\\\\?\\UNC\\server\\share\\dir\\"), unc_expected);
        assert_eq!(normalized("//server/share/dir/"), unc_expected);
        assert!(junction_layout::same_normalized_path(
            &utf16("C:\\X2\\exefs"),
            &utf16("c:/x2/exefs/")
        ));
        assert_eq!(
            junction_layout::normalize_for_comparison(&utf16("C:\\X2\\exefs\\")),
            "c:\\x2\\exefs"
        );
        assert_eq!(
            junction_layout::normalize_for_comparison(&utf16("C:\\")),
            "c:\\"
        );

        let mut with_nul = utf16("C:\\X2\\exefs");
        with_nul.push(0);
        for invalid in [
            String::new(),
            "X2\\exefs".to_string(),
            "C:relative".to_string(),
            "\\??\\C:\\X2".to_string(),
            "\\\\.\\C:\\X2".to_string(),
            "\\\\?\\Volume{01234567-89ab-cdef-0123-456789abcdef}\\x".to_string(),
            "\\\\server".to_string(),
            "C:\\X2\\..\\..\\escape".to_string(),
        ] {
            assert!(
                junction_layout::normalize_junction_path(&utf16(&invalid)).is_err(),
                "{invalid:?} must be rejected"
            );
        }
        assert!(junction_layout::normalize_junction_path(&with_nul).is_err());

        let maximum = format!("C:\\{}", "a".repeat(4086));
        assert_eq!(maximum.chars().count(), 4089);
        let names = junction_layout::normalize_junction_path(&utf16(&maximum)).unwrap();
        let buffer = junction_layout::build_mount_point_reparse_buffer(&names).unwrap();
        assert_eq!(buffer.len(), 16384);
        let too_long = format!("C:\\{}", "a".repeat(4087));
        let names = junction_layout::normalize_junction_path(&utf16(&too_long)).unwrap();
        let error = junction_layout::build_mount_point_reparse_buffer(&names).unwrap_err();
        assert!(error.contains("too long"), "{error}");
    }

    #[test]
    fn reparse_parser_handles_relative_symlinks_and_rejects_malformed_data() {
        let substitute = utf16("..\\target");
        let print = utf16("..\\target");
        let data_length = 12 + substitute.len() * 2 + 2 + print.len() * 2 + 2;
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&junction_layout::IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        buffer.extend_from_slice(&(data_length as u16).to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&(substitute.len() as u16 * 2).to_le_bytes());
        buffer.extend_from_slice(&((substitute.len() as u16 * 2) + 2).to_le_bytes());
        buffer.extend_from_slice(&(print.len() as u16 * 2).to_le_bytes());
        buffer.extend_from_slice(&1_u32.to_le_bytes());
        buffer.extend_from_slice(&wide_bytes(&substitute));
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&wide_bytes(&print));
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        let parsed = junction_layout::parse_reparse_record(&buffer).unwrap();
        assert_eq!(parsed.symlink_flags, Some(1));
        assert_eq!(
            String::from_utf16(&junction_layout::display_target(&parsed)).unwrap(),
            "..\\target"
        );

        let names =
            junction_layout::normalize_junction_path(&utf16("\\\\server\\share\\dir")).unwrap();
        let mount = junction_layout::build_mount_point_reparse_buffer(&names).unwrap();
        let parsed = junction_layout::parse_reparse_record(&mount).unwrap();
        assert_eq!(
            String::from_utf16(&junction_layout::display_target(&parsed)).unwrap(),
            "\\\\server\\share\\dir"
        );

        assert!(junction_layout::parse_reparse_record(&[0u8; 4]).is_err());
        let mut bad_tag = mount.clone();
        bad_tag[0..4].copy_from_slice(&0x8000_0001_u32.to_le_bytes());
        assert!(junction_layout::parse_reparse_record(&bad_tag).is_err());
        let mut short_data = mount.clone();
        short_data[4..6].copy_from_slice(&8_u16.to_le_bytes());
        assert!(junction_layout::parse_reparse_record(&short_data).is_err());
        let mut odd_offset = mount.clone();
        odd_offset[10..12].copy_from_slice(&1_u16.to_le_bytes());
        assert!(junction_layout::parse_reparse_record(&odd_offset).is_err());
        let mut out_of_range = mount.clone();
        out_of_range[10..12].copy_from_slice(&4094_u16.to_le_bytes());
        assert!(junction_layout::parse_reparse_record(&out_of_range).is_err());
    }

    #[test]
    fn inspect_path_entry_classifies_without_following_links() {
        let root = temp_dir("classify");
        let host = SystemHostFs;
        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("file"), b"data").unwrap();
        let file = root.join("real-file");
        fs::write(&file, b"data").unwrap();
        let link = root.join("link");
        host.link_dir(&target, &link).unwrap();
        match inspect_path_entry(&link).unwrap() {
            PathEntryKind::Symlink {
                target: observed, ..
            }
            | PathEntryKind::Junction { target: observed } => {
                assert!(host.same_path(&observed, &target));
            }
            other => panic!("unexpected link classification: {other:?}"),
        }
        assert!(inspect_path_entry(&link).unwrap().is_link());
        assert_eq!(
            inspect_path_entry(&target).unwrap(),
            PathEntryKind::Directory
        );
        assert_eq!(inspect_path_entry(&file).unwrap(), PathEntryKind::File);
        assert_eq!(
            inspect_path_entry(&root.join("missing")).unwrap(),
            PathEntryKind::Absent
        );
        let error = host.remove_link(&target).unwrap_err().to_string();
        assert!(error.contains("real directory"), "{error}");
        assert!(target.join("file").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ensure_directory_link_recovers_empty_directories_and_preserves_foreign_data() {
        let root = temp_dir("ensure-link");
        let install = root.join("install");
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("marker"), b"data").unwrap();
        let valid = |path: &Path| path.join("marker").is_file();

        let exefs = install.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        assert!(ensure_directory_link(&install, "exefs", &source, valid, "TEST").unwrap());
        assert!(exefs.join("marker").is_file());
        assert!(inspect_path_entry(&exefs).unwrap().is_link());
        assert!(!ensure_directory_link(&install, "exefs", &source, valid, "TEST").unwrap());

        let romfs = install.join("romfs");
        fs::create_dir_all(&romfs).unwrap();
        fs::write(romfs.join("foreign"), b"keep").unwrap();
        let error = ensure_directory_link(&install, "romfs", &source, valid, "TEST").unwrap_err();
        assert!(
            error.contains("does not contain the expected TEST data"),
            "{error}"
        );
        assert_eq!(fs::read(romfs.join("foreign")).unwrap(), b"keep");

        let valid_dir = install.join("valid");
        fs::create_dir_all(&valid_dir).unwrap();
        fs::write(valid_dir.join("marker"), b"own").unwrap();
        assert!(!ensure_directory_link(&install, "valid", &source, valid, "TEST").unwrap());
        assert!(!fs::symlink_metadata(&valid_dir)
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_directory_link_keeps_unix_refusal_for_stale_symlinks() {
        let root = temp_dir("ensure-stale-link");
        let install = root.join("install");
        let source = root.join("source");
        let old = root.join("old");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::write(source.join("marker"), b"data").unwrap();
        fs::write(old.join("foreign"), b"keep").unwrap();
        fs::create_dir_all(&install).unwrap();
        std::os::unix::fs::symlink(&old, install.join("exefs")).unwrap();
        let valid = |path: &Path| path.join("marker").is_file();
        let error = ensure_directory_link(&install, "exefs", &source, valid, "TEST").unwrap_err();
        assert!(error.contains("not a usable TEST exefs link"), "{error}");
        assert!(install.join("exefs").is_symlink());
        assert_eq!(fs::read(old.join("foreign")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn link_dir_with_fallback_copies_tree_on_unsupported_and_preserves_other_errors() {
        struct UnsupportedLinkFs;
        impl HostFs for UnsupportedLinkFs {
            fn free_bytes(&self, _path: &Path) -> Result<Option<u64>, HostFsError> {
                Ok(None)
            }
            fn available_memory(&self) -> Result<Option<u64>, HostFsError> {
                Ok(None)
            }
            fn advisory_lock(&self, _path: &Path, _timeout: Duration) -> Result<Box<dyn HostLock>, HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn atomic_write(&self, _path: &Path, _bytes: &[u8]) -> Result<(), HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn atomic_replace(&self, _staged: &Path, _target: &Path) -> Result<(), HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn link_dir(&self, _target: &Path, _link: &Path) -> Result<DirLinkOutcome, HostFsError> {
                Err(HostFsError::Unsupported("reparse points not supported on exFAT".into()))
            }
            fn remove_link(&self, _link: &Path) -> Result<(), HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn is_reparse(&self, _path: &Path) -> bool {
                false
            }
            fn same_path(&self, left: &Path, right: &Path) -> bool {
                left == right
            }
            fn image_identity(&self, _path: &Path) -> Result<ImageIdentity, HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn pe_identity(&self, _path: &Path) -> Result<PeIdentity, HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn find_executable(&self, _name: &str) -> Option<PathBuf> {
                None
            }
        }

        let root = temp_dir("link-fallback");
        let source = root.join("source");
        let nested = source.join("sub");
        let install = root.join("install");
        let link = install.join("exefs");
        fs::create_dir_all(&nested).unwrap();
        fs::write(source.join("main"), b"nso0-main").unwrap();
        fs::write(nested.join("extra.bin"), b"payload").unwrap();

        let outcome = link_dir_with_fallback(&UnsupportedLinkFs, &source, &link).unwrap();
        assert_eq!(outcome, DirLinkOutcome::CopyFallback);
        assert_eq!(fs::read(link.join("main")).unwrap(), b"nso0-main");
        assert_eq!(fs::read(link.join("sub/extra.bin")).unwrap(), b"payload");

        let valid = |path: &Path| path.join("main").is_file();
        assert!(!ensure_directory_link(&install, "exefs", &source, valid, "XBX").unwrap());

        struct IoErrorFs;
        impl HostFs for IoErrorFs {
            fn free_bytes(&self, _path: &Path) -> Result<Option<u64>, HostFsError> {
                Ok(None)
            }
            fn available_memory(&self) -> Result<Option<u64>, HostFsError> {
                Ok(None)
            }
            fn advisory_lock(&self, _path: &Path, _timeout: Duration) -> Result<Box<dyn HostLock>, HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn atomic_write(&self, _path: &Path, _bytes: &[u8]) -> Result<(), HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn atomic_replace(&self, _staged: &Path, _target: &Path) -> Result<(), HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn link_dir(&self, _target: &Path, _link: &Path) -> Result<DirLinkOutcome, HostFsError> {
                Err(HostFsError::Io("existing non-empty directory".into()))
            }
            fn remove_link(&self, _link: &Path) -> Result<(), HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn is_reparse(&self, _path: &Path) -> bool {
                false
            }
            fn same_path(&self, left: &Path, right: &Path) -> bool {
                left == right
            }
            fn image_identity(&self, _path: &Path) -> Result<ImageIdentity, HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn pe_identity(&self, _path: &Path) -> Result<PeIdentity, HostFsError> {
                Err(HostFsError::Unsupported("not used".into()))
            }
            fn find_executable(&self, _name: &str) -> Option<PathBuf> {
                None
            }
        }

        let err = link_dir_with_fallback(&IoErrorFs, &source, &root.join("other")).unwrap_err();
        assert!(matches!(err, HostFsError::Io(_)));
        let _ = fs::remove_dir_all(root);
    }
}
