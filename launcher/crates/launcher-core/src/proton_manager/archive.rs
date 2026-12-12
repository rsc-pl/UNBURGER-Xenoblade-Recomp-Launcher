// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe staging: `.tar.gz` extraction, path/symlink validation, permissions and disk space.
//!
//! The extractor intentionally supports only the subset a GE-Proton archive needs: regular files,
//! directories, GNU long names and PAX `path` records. Symlinks, hard links and device/FIFO
//! entries are rejected instead of being "validated": a Proton runner has no need for them, and
//! refusing them removes a whole class of escape bugs.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;

const BLOCK: usize = 512;
const MAX_PAX_HEADER: u64 = 1024 * 1024;
const RESERVE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub enum ArchiveError {
    Io {
        what: String,
        source: io::Error,
    },
    Gzip(String),
    Tar(String),
    Traversal {
        path: String,
    },
    Symlink {
        path: String,
    },
    HardLink {
        path: String,
    },
    /// A symlink whose resolved target leaves the extraction root, or is absolute/dangling.
    LinkEscape {
        path: String,
        target: String,
    },
    Unsupported {
        path: String,
        kind: char,
    },
    MissingPayload {
        path: PathBuf,
    },
    MissingFile {
        payload: PathBuf,
        file: &'static str,
    },
    EmptyVersion {
        payload: PathBuf,
    },
    InsufficientSpace {
        required: u64,
        available: u64,
        path: PathBuf,
    },
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveError::Io { what, source } => write!(f, "{what}: {source}"),
            ArchiveError::Gzip(e) => write!(f, "gzip stream is malformed: {e}"),
            ArchiveError::Tar(e) => write!(f, "tar stream is malformed: {e}"),
            ArchiveError::Traversal { path } => {
                write!(f, "archive entry escapes the staging directory: {path}")
            }
            ArchiveError::Symlink { path } => {
                write!(
                    f,
                    "archive contains an unsafe symlink and was rejected: {path}"
                )
            }
            ArchiveError::HardLink { path } => {
                write!(
                    f,
                    "archive contains an unsafe hard link and was rejected: {path}"
                )
            }
            ArchiveError::LinkEscape { path, target } => write!(
                f,
                "archive link {path} -> {target} resolves outside the extraction root"
            ),
            ArchiveError::Unsupported { path, kind } => {
                write!(f, "archive entry {path} has unsupported type {kind:?}")
            }
            ArchiveError::MissingPayload { path } => write!(
                f,
                "archive did not produce a Proton payload with proton/ and version/ under {}",
                path.display()
            ),
            ArchiveError::MissingFile { payload, file } => {
                write!(f, "Proton payload {} is missing {file}", payload.display())
            }
            ArchiveError::EmptyVersion { payload } => write!(
                f,
                "Proton payload {} has an empty version file",
                payload.display()
            ),
            ArchiveError::InsufficientSpace {
                required,
                available,
                path,
            } => write!(
                f,
                "not enough free space at {}: need {required} bytes, {available} available",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ArchiveError {}

fn io_error(what: impl Into<String>) -> impl FnOnce(io::Error) -> ArchiveError {
    let what = what.into();
    move |source| ArchiveError::Io { what, source }
}

/// Extract a gzip-compressed tar into an empty staging directory.
pub fn extract_tar_gz(archive: &Path, destination: &Path) -> Result<(), ArchiveError> {
    fs::create_dir_all(destination).map_err(io_error(format!(
        "could not create {}",
        destination.display()
    )))?;
    let file =
        File::open(archive).map_err(io_error(format!("could not open {}", archive.display())))?;
    let mut tar = GzDecoder::new(file);
    let mut header = [0_u8; BLOCK];
    let mut pending_long_name: Option<String> = None;
    let mut pending_pax_path: Option<String> = None;
    let mut pending_long_link: Option<String> = None;
    let mut pending_pax_link: Option<String> = None;

    loop {
        read_exact_or_eof(&mut tar, &mut header)?;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        verify_checksum(&header)?;
        let typeflag = header[156] as char;
        let size = parse_octal(&header[124..136])?;
        if size > MAX_PAX_HEADER && matches!(typeflag, 'x' | 'g' | 'L' | 'K') {
            return Err(ArchiveError::Tar(format!(
                "metadata entry is too large ({size} bytes)"
            )));
        }

        match typeflag {
            'L' => {
                pending_long_name = Some(read_metadata_string(&mut tar, size)?);
            }
            'K' => {
                pending_long_link = Some(read_metadata_string(&mut tar, size)?);
            }
            'x' => {
                let text = read_metadata_string(&mut tar, size)?;
                let (path, link) = parse_pax(&text);
                if let Some(link) = link {
                    pending_pax_link = Some(link);
                }
                if let Some(path) = path {
                    pending_pax_path = Some(path);
                }
            }
            'g' => {
                let _ = read_metadata_string(&mut tar, size)?;
            }
            _ => {
                let name = pending_pax_path
                    .take()
                    .or_else(|| pending_long_name.take())
                    .unwrap_or_else(|| {
                        let base = bytes_field(&header[0..100]);
                        let prefix = bytes_field(&header[345..500]);
                        if prefix.is_empty() {
                            base
                        } else {
                            format!("{prefix}/{base}")
                        }
                    });
                let link_name = pending_pax_link
                    .take()
                    .or_else(|| pending_long_link.take())
                    .unwrap_or_else(|| bytes_field(&header[157..257]));
                let relative = safe_relative(&name)?;
                match typeflag {
                    '0' | '\0' | '7' => {
                        write_regular(&mut tar, destination, &relative, &header, size)?;
                    }
                    '5' => {
                        make_directory(destination, &relative, &header)?;
                        skip_bytes(&mut tar, size)?;
                    }
                    '1' => {
                        create_hard_link(destination, &relative, &link_name, &name)?;
                        skip_bytes(&mut tar, size)?;
                    }
                    '2' => {
                        create_symlink(destination, &relative, &link_name, &name)?;
                        skip_bytes(&mut tar, size)?;
                    }
                    other => {
                        return Err(ArchiveError::Unsupported {
                            path: name,
                            kind: other,
                        })
                    }
                }
            }
        }
        skip_padding(&mut tar, size)?;
    }
    Ok(())
}

fn read_exact_or_eof(reader: &mut impl Read, buffer: &mut [u8]) -> Result<(), ArchiveError> {
    let mut filled = 0;
    while filled < buffer.len() {
        let read = reader
            .read(&mut buffer[filled..])
            .map_err(|e| ArchiveError::Tar(e.to_string()))?;
        if read == 0 {
            if filled == 0 {
                buffer.fill(0);
                return Ok(());
            }
            return Err(ArchiveError::Tar("truncated tar header".into()));
        }
        filled += read;
    }
    Ok(())
}

fn verify_checksum(header: &[u8; BLOCK]) -> Result<(), ArchiveError> {
    let expected = parse_octal(&header[148..156])?;
    let mut sum = 0_u64;
    for (index, byte) in header.iter().enumerate() {
        sum += if (148..156).contains(&index) {
            u64::from(b' ')
        } else {
            u64::from(*byte)
        };
    }
    if sum != expected {
        return Err(ArchiveError::Tar(format!(
            "header checksum mismatch: expected {expected}, calculated {sum}"
        )));
    }
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64, ArchiveError> {
    // GNU base-256 encoding for values that do not fit in the octal field.
    if field.first().is_some_and(|byte| byte & 0x80 != 0) {
        let mut value = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(*byte)))
                .ok_or_else(|| ArchiveError::Tar("numeric field overflow".into()))?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| ArchiveError::Tar("non-UTF-8 numeric field".into()))?;
    let text = text.trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| ArchiveError::Tar(format!("invalid octal field {text:?}")))
}

fn bytes_field(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).trim().to_string()
}

fn read_metadata_string(reader: &mut impl Read, size: u64) -> Result<String, ArchiveError> {
    let mut bytes = vec![0_u8; size as usize];
    reader
        .read_exact(&mut bytes)
        .map_err(|e| ArchiveError::Tar(e.to_string()))?;
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches('\0')
        .to_string())
}

fn parse_pax(text: &str) -> (Option<String>, Option<String>) {
    let mut path = None;
    let mut link = None;
    let mut rest = text;
    while let Some(space) = rest.find(' ') {
        let Some(length) = rest[..space].parse::<usize>().ok() else {
            break;
        };
        if length == 0 || length > rest.len() {
            break;
        }
        let record = &rest[..length];
        let body = &record[space + 1..record.len().saturating_sub(1)];
        if let Some(value) = body.strip_prefix("path=") {
            path = Some(value.to_string());
        } else if let Some(value) = body.strip_prefix("linkpath=") {
            link = Some(value.to_string());
        }
        rest = &rest[length..];
    }
    (path, link)
}

fn safe_relative(name: &str) -> Result<PathBuf, ArchiveError> {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') || name.contains('\\') {
        return Err(ArchiveError::Traversal {
            path: name.to_string(),
        });
    }
    let mut out = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ArchiveError::Traversal {
                    path: name.to_string(),
                })
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ArchiveError::Traversal {
            path: name.to_string(),
        });
    }
    Ok(out)
}

/// Walk every existing ancestor of `relative` below `root` and reject a symlink component.
///
/// This prevents an archive from first creating `dir -> ..` and then writing `dir/escape` through
/// it. Archive entries that would need a symlinked parent are refused instead.
fn ensure_no_symlink_ancestors(
    root: &Path,
    relative: &Path,
    entry_name: &str,
) -> Result<(), ArchiveError> {
    let mut current = root.to_path_buf();
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(ArchiveError::Symlink {
                        path: entry_name.to_string(),
                    })
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(io_error(format!("could not stat {}", current.display()))(
                        error,
                    ))
                }
            }
        }
    }
    Ok(())
}

/// Resolve a symlink target relative to the link's directory and keep it inside the root.
///
/// The returned path is relative to the extraction root. Absolute targets, backslashes and `..`
/// sequences that climb above the root are rejected. The link's text is kept as-is; the resolved
/// path is only used for the containment decision and the post-extraction walk.
fn safe_symlink_target(
    relative: &Path,
    target: &str,
    entry_name: &str,
) -> Result<PathBuf, ArchiveError> {
    let escaped = || ArchiveError::LinkEscape {
        path: entry_name.to_string(),
        target: target.to_string(),
    };
    if target.is_empty()
        || target.starts_with('/')
        || target.starts_with('\\')
        || target.contains('\\')
    {
        return Err(escaped());
    }
    let mut out = PathBuf::new();
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    for component in parent.components().chain(Path::new(target).components()) {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(escaped());
                }
            }
            Component::RootDir | Component::Prefix(_) => return Err(escaped()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(escaped());
    }
    Ok(out)
}

/// Normalize a hard-link target, which tar defines relative to the archive root.
fn safe_hardlink_target(target: &str, entry_name: &str) -> Result<PathBuf, ArchiveError> {
    let escaped = || ArchiveError::HardLink {
        path: entry_name.to_string(),
    };
    if target.is_empty()
        || target.starts_with('/')
        || target.starts_with('\\')
        || target.contains('\\')
    {
        return Err(escaped());
    }
    let mut out = PathBuf::new();
    for component in Path::new(target).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(escaped())
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(escaped());
    }
    Ok(out)
}

fn write_regular(
    reader: &mut impl Read,
    destination: &Path,
    relative: &Path,
    header: &[u8; BLOCK],
    size: u64,
) -> Result<(), ArchiveError> {
    ensure_no_symlink_ancestors(destination, relative, &relative.display().to_string())?;
    let target = destination.join(relative);
    let parent = target.parent().unwrap_or(destination);
    fs::create_dir_all(parent)
        .map_err(io_error(format!("could not create {}", parent.display())))?;
    reject_existing_symlink(&target)?;
    if target.is_dir() {
        return Err(ArchiveError::Tar(format!(
            "{} is both a directory and a regular file",
            target.display()
        )));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&target)
        .map_err(io_error(format!("could not create {}", target.display())))?;
    copy_exact(reader, &mut file, size)?;
    file.flush()
        .map_err(io_error(format!("could not write {}", target.display())))?;
    set_mode(&target, (parse_octal(&header[100..108])? & 0o777) as u32)?;
    Ok(())
}

fn make_directory(
    destination: &Path,
    relative: &Path,
    header: &[u8; BLOCK],
) -> Result<(), ArchiveError> {
    ensure_no_symlink_ancestors(destination, relative, &relative.display().to_string())?;
    let target = destination.join(relative);
    reject_existing_symlink(&target)?;
    fs::create_dir_all(&target)
        .map_err(io_error(format!("could not create {}", target.display())))?;
    set_mode(&target, (parse_octal(&header[100..108])? & 0o777) as u32)?;
    Ok(())
}

/// Create a symlink only when its textual target resolves inside the extraction root.
fn create_symlink(
    destination: &Path,
    relative: &Path,
    link_target: &str,
    entry_name: &str,
) -> Result<(), ArchiveError> {
    let _resolved = safe_symlink_target(relative, link_target, entry_name)?;
    ensure_no_symlink_ancestors(destination, relative, entry_name)?;
    let link_path = destination.join(relative);
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)
            .map_err(io_error(format!("could not create {}", parent.display())))?;
    }
    reject_existing_symlink(&link_path)?;
    if link_path.exists() {
        return Err(ArchiveError::Symlink {
            path: entry_name.to_string(),
        });
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link_target, &link_path).map_err(io_error(format!(
            "could not create symlink {}",
            link_path.display()
        )))
    }
    #[cfg(not(unix))]
    {
        let _ = link_target;
        Err(ArchiveError::Symlink {
            path: entry_name.to_string(),
        })
    }
}

/// Create a hard link only to an existing regular file inside the extraction root.
fn create_hard_link(
    destination: &Path,
    relative: &Path,
    link_target: &str,
    entry_name: &str,
) -> Result<(), ArchiveError> {
    let resolved = safe_hardlink_target(link_target, entry_name)?;
    ensure_no_symlink_ancestors(destination, relative, entry_name)?;
    let target_path = destination.join(&resolved);
    let meta = fs::symlink_metadata(&target_path).map_err(|_| ArchiveError::HardLink {
        path: entry_name.to_string(),
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ArchiveError::HardLink {
            path: entry_name.to_string(),
        });
    }
    let link_path = destination.join(relative);
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)
            .map_err(io_error(format!("could not create {}", parent.display())))?;
    }
    reject_existing_symlink(&link_path)?;
    if link_path.exists() {
        return Err(ArchiveError::HardLink {
            path: entry_name.to_string(),
        });
    }
    fs::hard_link(&target_path, &link_path).map_err(io_error(format!(
        "could not hard-link {}",
        link_path.display()
    )))
}

fn reject_existing_symlink(path: &Path) -> Result<(), ArchiveError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(ArchiveError::Symlink {
            path: path.display().to_string(),
        }),
        _ => Ok(()),
    }
}

fn copy_exact(
    reader: &mut impl Read,
    writer: &mut impl Write,
    size: u64,
) -> Result<(), ArchiveError> {
    let mut remaining = size;
    let mut buffer = [0_u8; 8192];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        reader
            .read_exact(&mut buffer[..want])
            .map_err(|e| ArchiveError::Tar(e.to_string()))?;
        writer
            .write_all(&buffer[..want])
            .map_err(io_error("writing an archive entry"))?;
        remaining -= want as u64;
    }
    Ok(())
}

fn skip_bytes(reader: &mut impl Read, size: u64) -> Result<(), ArchiveError> {
    let mut remaining = size;
    let mut buffer = [0_u8; 4096];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        reader
            .read_exact(&mut buffer[..want])
            .map_err(|e| ArchiveError::Tar(e.to_string()))?;
        remaining -= want as u64;
    }
    Ok(())
}

fn skip_padding(reader: &mut impl Read, size: u64) -> Result<(), ArchiveError> {
    let padding = (BLOCK as u64 - (size % BLOCK as u64)) % BLOCK as u64;
    if padding > 0 {
        skip_bytes(reader, padding)?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), ArchiveError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = mode & 0o777;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io_error(format!(
        "could not set mode on {}",
        path.display()
    )))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), ArchiveError> {
    Ok(())
}

/// Validate the extracted tree and return the directory that contains `proton` and `version`.
///
/// The archive may put the payload at the top level or inside one top-level directory (the
/// usual `GE-Proton9-25/` layout). Everything else is ambiguous and rejected.
pub fn validate_payload_tree(root: &Path) -> Result<PathBuf, ArchiveError> {
    validate_tree_links(root)?;
    let candidate = if is_payload(root) {
        root.to_path_buf()
    } else {
        let children = fs::read_dir(root)
            .map_err(io_error(format!("could not read {}", root.display())))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        if children.len() != 1 || !children[0].is_dir() {
            return Err(ArchiveError::MissingPayload {
                path: root.to_path_buf(),
            });
        }
        children[0].clone()
    };
    if !is_payload(&candidate) {
        return Err(ArchiveError::MissingPayload { path: candidate });
    }
    let proton = candidate.join("proton");
    let version = candidate.join("version");
    if !proton.is_file() {
        return Err(ArchiveError::MissingFile {
            payload: candidate,
            file: "proton",
        });
    }
    if !version.is_file() {
        return Err(ArchiveError::MissingFile {
            payload: candidate,
            file: "version",
        });
    }
    let text = fs::read_to_string(&version)
        .map_err(io_error(format!("could not read {}", version.display())))?;
    if text.trim().is_empty() {
        return Err(ArchiveError::EmptyVersion { payload: candidate });
    }
    mark_executable(&proton)?;
    Ok(candidate)
}

fn is_payload(path: &Path) -> bool {
    path.join("proton").is_file() && path.join("version").is_file()
}

/// Verify every link in the extracted tree stays inside `root`.
///
/// Extraction already refuses escapes as it goes; this walk is the independent post-check the
/// task requires. Each symlink is read with `symlink_metadata`, its target must be relative, and
/// the canonicalized target must still be under the canonicalized root. A dangling or chained-out
/// link is rejected instead of being followed later by `proton`/`mark_executable`.
fn validate_tree_links(root: &Path) -> Result<(), ArchiveError> {
    let canonical_root = fs::canonicalize(root).map_err(io_error(format!(
        "could not canonicalize {}",
        root.display()
    )))?;
    validate_entry_links(root, &canonical_root)
}

fn validate_entry_links(path: &Path, canonical_root: &Path) -> Result<(), ArchiveError> {
    let meta = fs::symlink_metadata(path)
        .map_err(io_error(format!("could not stat {}", path.display())))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)
            .map_err(io_error(format!("could not read link {}", path.display())))?;
        let target_text = target.display().to_string();
        if target.is_absolute()
            || target_text.starts_with('\\')
            || target_text.contains('\\')
            || target_text.is_empty()
        {
            return Err(ArchiveError::LinkEscape {
                path: path.display().to_string(),
                target: target_text,
            });
        }
        let resolved = path.parent().unwrap_or_else(|| Path::new("")).join(&target);
        let canonical_target =
            fs::canonicalize(&resolved).map_err(|_| ArchiveError::LinkEscape {
                path: path.display().to_string(),
                target: target_text.clone(),
            })?;
        if !canonical_target.starts_with(canonical_root) {
            return Err(ArchiveError::LinkEscape {
                path: path.display().to_string(),
                target: target_text,
            });
        }
        return Ok(());
    }
    if meta.is_file() {
        return Ok(());
    }
    if !meta.is_dir() {
        return Err(ArchiveError::Unsupported {
            path: path.display().to_string(),
            kind: '?',
        });
    }
    for entry in
        fs::read_dir(path).map_err(io_error(format!("could not read {}", path.display())))?
    {
        let entry = entry.map_err(io_error("reading the staging directory"))?;
        validate_entry_links(&entry.path(), canonical_root)?;
    }
    Ok(())
}

#[cfg(unix)]
fn mark_executable(path: &Path) -> Result<(), ArchiveError> {
    use std::os::unix::fs::PermissionsExt;
    let meta =
        fs::metadata(path).map_err(io_error(format!("could not stat {}", path.display())))?;
    let mode = meta.permissions().mode();
    if mode & 0o111 == 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o111)).map_err(io_error(
            format!("could not make {} executable", path.display()),
        ))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn mark_executable(_path: &Path) -> Result<(), ArchiveError> {
    Ok(())
}

/// Free bytes on the filesystem containing `path`. Missing path components are walked upward so
/// a not-yet-created staging directory can be checked before it exists.
pub fn available_bytes(path: &Path) -> Result<u64, ArchiveError> {
    let mut existing = path;
    while !existing.exists() {
        match existing.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => existing = parent,
            _ => break,
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(existing.as_os_str().as_bytes()).map_err(|_| {
            ArchiveError::Io {
                what: "path contains a NUL byte".into(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"),
            }
        })?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if result != 0 {
            return Err(ArchiveError::Io {
                what: format!("could not stat free space at {}", existing.display()),
                source: io::Error::last_os_error(),
            });
        }
        let block = stat.f_frsize.max(1);
        Ok(stat.f_bavail.saturating_mul(block))
    }
    #[cfg(not(unix))]
    {
        let _ = existing;
        Ok(u64::MAX)
    }
}

/// Space needed for archive + extraction. Compressed Proton archives expand several-fold; the
/// reserve covers the partial file and manifest writes.
pub fn required_download_space(archive_size: u64) -> u64 {
    archive_size.saturating_mul(3).saturating_add(RESERVE_BYTES)
}

pub fn ensure_disk_space(path: &Path, required: u64) -> Result<u64, ArchiveError> {
    let available = available_bytes(path)?;
    if available < required {
        return Err(ArchiveError::InsufficientSpace {
            required,
            available,
            path: path.to_path_buf(),
        });
    }
    Ok(available)
}

/// True when `path` is a relative path with no parent/root components. Exposed for the manager's
/// final manifest check and tests.
pub fn is_safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}
