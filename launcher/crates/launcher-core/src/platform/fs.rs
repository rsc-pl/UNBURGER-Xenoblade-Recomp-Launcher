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

/// Create a directory link that stores a relative target.
///
/// A relative link stays valid when the containing tree is renamed during a publish swap, so it
/// is used for extracted dump trees. NTFS junctions can only name absolute targets, so this helper
/// uses a directory symlink on Windows; a host without symlink privilege returns an error and the
/// caller falls back to a copy.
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
        std::os::windows::fs::symlink_dir(relative, link).map_err(|error| {
            HostFsError::Io(format!(
                "could not create directory link {} -> {}: {error}",
                link.display(),
                relative.display()
            ))
        })?;
        Ok(DirLinkOutcome::Symlink)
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
                HostFsError::Io(format!(
                    "could not link {} -> {}: {error}",
                    link.display(),
                    target.display()
                ))
            })?;
            Ok(DirLinkOutcome::Symlink)
        }
        #[cfg(windows)]
        {
            windows_impl::create_junction(target, link)?;
            Ok(DirLinkOutcome::Junction)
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
            windows_impl::remove_reparse_directory(link)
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

#[cfg(windows)]
mod windows_impl {
    use super::*;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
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
        fn RemoveDirectoryW(path: *const u16) -> i32;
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

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const OPEN_ALWAYS: u32 = 4;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
    const INVALID_HANDLE_VALUE: isize = -1;

    fn wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn free_bytes(path: &Path) -> Result<Option<u64>, HostFsError> {
        let wide_path = wide(path);
        let mut available = 0_u64;
        let mut total = 0_u64;
        let mut free = 0_u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide_path.as_ptr(), &mut available, &mut total, &mut free)
        };
        if ok == 0 {
            return Err(HostFsError::Io(format!(
                "could not query free space for {}",
                path.display()
            )));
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
        let wide_path = wide(path);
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
            return Err(HostFsError::Io(format!(
                "could not open lock file {}",
                path.display()
            )));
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

    pub(super) fn create_junction(target: &Path, link: &Path) -> Result<(), HostFsError> {
        use std::os::windows::ffi::OsStrExt;
        let wide_link = wide(link);
        let created = unsafe { CreateDirectoryW(wide_link.as_ptr(), std::ptr::null_mut()) };
        if created == 0 {
            return Err(HostFsError::Io(format!(
                "could not create junction directory {}",
                link.display()
            )));
        }
        let handle = unsafe {
            CreateFileW(
                wide_link.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let _ = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
            return Err(HostFsError::Io(format!(
                "could not open junction {}",
                link.display()
            )));
        }
        // SubstituteName uses the NT path prefix `\??\`; PrintName is the normal absolute target.
        let absolute = if target.is_absolute() {
            target.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(target),
                Err(error) => {
                    let _ = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
                    unsafe {
                        CloseHandle(handle);
                    }
                    return Err(HostFsError::Io(format!(
                        "could not resolve junction target {}: {error}",
                        target.display()
                    )));
                }
            }
        };
        let mut absolute_wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
        let print: Vec<u16> = absolute_wide
            .iter()
            .copied()
            .chain(std::iter::once(0))
            .collect();
        let mut substitute: Vec<u16> = r"\??\".encode_utf16().collect();
        substitute.extend(absolute_wide.drain(..).chain(std::iter::once(0)));
        let substitute_bytes = substitute.len() * 2;
        let print_bytes = print.len() * 2;
        if substitute_bytes > u16::MAX as usize || print_bytes > u16::MAX as usize {
            let _ = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
            unsafe {
                CloseHandle(handle);
            }
            return Err(HostFsError::Io(format!(
                "junction target {} is too long",
                target.display()
            )));
        }
        let data_length = 8 + substitute_bytes + print_bytes;
        if data_length > u16::MAX as usize {
            let _ = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
            unsafe {
                CloseHandle(handle);
            }
            return Err(HostFsError::Io(format!(
                "junction data for {} is too long",
                target.display()
            )));
        }
        let mut buffer = Vec::with_capacity(8 + data_length);
        buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buffer.extend_from_slice(&(data_length as u16).to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes()); // SubstituteNameOffset
        buffer.extend_from_slice(&(substitute_bytes as u16).to_le_bytes());
        buffer.extend_from_slice(&(substitute_bytes as u16).to_le_bytes()); // PrintNameOffset
        buffer.extend_from_slice(&(print_bytes as u16).to_le_bytes());
        for unit in substitute {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        for unit in print {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        let mut returned = 0_u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_REPARSE_POINT,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            let _ = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
            return Err(HostFsError::Io(format!(
                "could not set junction reparse point on {}",
                link.display()
            )));
        }
        Ok(())
    }

    pub(super) fn remove_reparse_directory(link: &Path) -> Result<(), HostFsError> {
        if !is_reparse(link) {
            return Err(HostFsError::Io(format!(
                "{} is not a reparse point",
                link.display()
            )));
        }
        let wide_link = wide(link);
        let ok = unsafe { RemoveDirectoryW(wide_link.as_ptr()) };
        if ok == 0 {
            return Err(HostFsError::Io(format!(
                "could not remove junction {}",
                link.display()
            )));
        }
        Ok(())
    }

    pub(super) fn is_reparse(path: &Path) -> bool {
        let wide_path = wide(path);
        let attributes = unsafe { GetFileAttributesW(wide_path.as_ptr()) };
        attributes != u32::MAX && attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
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

    #[test]
    fn pe_and_free_space_queries() {
        let host = SystemHostFs;
        assert!(host.free_bytes(Path::new(".")).unwrap().is_some());
        assert!(host.available_memory().unwrap().is_some());
        assert!(HostFs::image_identity(&host, Path::new("/bin/sh")).is_ok());
    }
}
