// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe inspection and extraction of the official UNBURGER Switch 2 archive.
//!
//! The real V0.9.4 Switch 2 archive contains:
//!
//! ```text
//! Xenoblade 2 Unburger SW2/
//!   romfs/ub/*.bdat                  4565 BDAT files, already in the dedicated `ub` folder
//!   exefs/8BEF68ED...E2E2.ips          785-byte IPS32 patch targeting the 3.0.1 main
//! ```
//!
//! The Switch 1 archive looks different (`romfs/bdat/jp/*.bdat`, no IPS). This module requires the
//! Switch 2 structure and rejects the Switch 1 layout; it never "converts" one into the other.
//! The only normalization allowed is removing an outer packaging folder. Every path inside
//! `romfs/` and `exefs/` is preserved exactly, including `romfs/ub` and the IPS filename.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::ips::{parse_ips, sha256_hex, IpsInfo};

pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpsFile {
    pub zip_path: String,
    pub file_name: String,
    pub info: IpsInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageStructure {
    /// Outer folder stripped during extraction, e.g. `Xenoblade 2 Unburger SW2`.
    pub outer_root: Option<String>,
    pub romfs_ub_files: usize,
    pub romfs_bdat_jp_files: usize,
    pub ips: Vec<IpsFile>,
    pub additional_files: Vec<String>,
    pub executable_entries: Vec<String>,
    pub total_uncompressed: u64,
}

impl PackageStructure {
    pub fn is_switch2_layout(&self) -> bool {
        self.romfs_ub_files > 0 && !self.ips.is_empty() && self.romfs_bdat_jp_files == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedPackage {
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub structure: PackageStructure,
    /// Build IDs carried by every IPS filename.
    pub ips_build_ids: Vec<String>,
    /// True when at least one IPS Build ID matches `expected_build_id` (when supplied).
    pub build_id_compatible: bool,
    pub reason: Option<String>,
}

impl ValidatedPackage {
    pub fn compatible(&self) -> bool {
        self.structure.is_switch2_layout() && self.build_id_compatible && self.reason.is_none()
    }
}

#[derive(Debug)]
pub enum ArchiveError {
    Io(String),
    Zip(String),
    UnsafePath(String),
    Symlink(String),
    TooLarge(String),
    Duplicate(String),
    NotSwitch2(String),
    Incompatible(String),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArchiveError::Io(s) => write!(f, "archive I/O error: {s}"),
            ArchiveError::Zip(s) => write!(f, "invalid ZIP archive: {s}"),
            ArchiveError::UnsafePath(s) => write!(f, "unsafe path in archive: {s}"),
            ArchiveError::Symlink(s) => write!(f, "symlink or special file in archive: {s}"),
            ArchiveError::TooLarge(s) => write!(f, "archive exceeds the safety limit: {s}"),
            ArchiveError::Duplicate(s) => write!(f, "duplicate path in archive: {s}"),
            ArchiveError::NotSwitch2(s) => write!(f, "not a Switch 2 UNBURGER archive: {s}"),
            ArchiveError::Incompatible(s) => write!(f, "incompatible archive: {s}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

pub fn file_sha256(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    io::copy(&mut f, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}

fn normalize_entry(name: &str) -> Result<PathBuf, ArchiveError> {
    if name.contains('\\') {
        return Err(ArchiveError::UnsafePath(name.into()));
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err(ArchiveError::UnsafePath(name.into()));
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(ArchiveError::UnsafePath(name.into())),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ArchiveError::UnsafePath(name.into()));
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) index: usize,
    pub(crate) zip_name: String,
    pub(crate) rel: PathBuf,
    pub(crate) is_dir: bool,
    pub(crate) size: u64,
    pub(crate) mode: Option<u32>,
}

pub(crate) fn collect_entries(
    archive: &mut ZipArchive<File>,
) -> Result<(Vec<Entry>, Option<PathBuf>), ArchiveError> {
    if archive.len() > MAX_ENTRIES {
        return Err(ArchiveError::TooLarge(format!(
            "{} entries (max {MAX_ENTRIES})",
            archive.len()
        )));
    }
    let mut entries = Vec::with_capacity(archive.len());
    let mut total = 0u64;
    let mut seen = BTreeSet::new();
    for i in 0..archive.len() {
        let f = archive
            .by_index(i)
            .map_err(|e| ArchiveError::Zip(e.to_string()))?;
        let rel = normalize_entry(f.name())?;
        let mode = f.unix_mode();
        if mode.is_some_and(|m| m & 0o170000 == 0o120000) {
            return Err(ArchiveError::Symlink(f.name().into()));
        }
        if !f.is_dir() {
            total = total.saturating_add(f.size());
            if total > MAX_UNCOMPRESSED_BYTES {
                return Err(ArchiveError::TooLarge(format!(
                    "{total} uncompressed bytes (max {MAX_UNCOMPRESSED_BYTES})"
                )));
            }
        }
        let key = rel.to_string_lossy().to_string();
        if !seen.insert(key.clone()) {
            return Err(ArchiveError::Duplicate(key));
        }
        entries.push(Entry {
            index: i,
            zip_name: f.name().to_string(),
            rel,
            is_dir: f.is_dir(),
            size: f.size(),
            mode,
        });
    }

    // A single wrapping folder is packaging, not content. Strip only that one component.
    let firsts: BTreeSet<&std::ffi::OsStr> = entries
        .iter()
        .filter_map(|e| {
            e.rel.components().next().and_then(|c| match c {
                Component::Normal(p) => Some(p),
                _ => None,
            })
        })
        .collect();
    let has_root_file = entries
        .iter()
        .any(|e| e.rel.components().count() == 1 && !e.is_dir);
    // Only packaging wrappers are stripped. A real archive may legitimately have a single
    // top-level semantic directory (`voice_subtitles/`, `romfs/`, `exefs/`); stripping it would
    // relocate the payload, so those names are never treated as wrappers.
    const SEMANTIC_ROOTS: &[&str] = &[
        "romfs",
        "exefs",
        "voice_subtitles",
        "atmosphere",
        "contents",
    ];
    let outer = if firsts.len() == 1 && !has_root_file {
        let first = firsts.into_iter().next().unwrap();
        let name = first.to_string_lossy().to_ascii_lowercase();
        if SEMANTIC_ROOTS.contains(&name.as_str()) {
            None
        } else {
            Some(PathBuf::from(first))
        }
    } else {
        None
    };
    Ok((entries, outer))
}

pub(crate) fn strip_outer<'a>(rel: &'a Path, outer: Option<&Path>) -> Option<&'a Path> {
    match outer {
        Some(root) => rel.strip_prefix(root).ok(),
        None => Some(rel),
    }
}

/// Inspect an archive without writing anything. `expected_build_id` is the installed `main`
/// NSO Build ID; when supplied, at least one IPS must match it.
pub fn inspect_archive(
    path: &Path,
    expected_build_id: Option<&str>,
) -> Result<ValidatedPackage, ArchiveError> {
    let archive_bytes = fs::metadata(path)
        .map_err(|e| ArchiveError::Io(e.to_string()))?
        .len();
    let archive_sha256 = file_sha256(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let file = File::open(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| ArchiveError::Zip(e.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;

    let mut romfs_ub = 0usize;
    let mut romfs_bdat_jp = 0usize;
    let mut ips = Vec::new();
    let mut additional = Vec::new();
    let mut executable = Vec::new();
    let mut total = 0u64;

    for e in &entries {
        if e.is_dir {
            continue;
        }
        total = total.saturating_add(e.size);
        if e.mode.is_some_and(|m| m & 0o111 != 0) {
            executable.push(e.zip_name.clone());
        }
        let Some(rel) = strip_outer(&e.rel, outer.as_deref()) else {
            continue;
        };
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.starts_with("romfs/ub/") && s.to_ascii_lowercase().ends_with(".bdat") {
            romfs_ub += 1;
        } else if s.starts_with("romfs/bdat/") || s.starts_with("romfs/mod/bdat/") {
            // XB2 and XB1 use `romfs/bdat`; the XBX Switch 1 archive uses `romfs/mod/bdat`.
            romfs_bdat_jp += 1;
        } else if let Some(name) = s.strip_prefix("exefs/") {
            if name.contains('/') {
                additional.push(s.clone());
                continue;
            }
            if !name.to_ascii_lowercase().ends_with(".ips") {
                additional.push(s.clone());
                continue;
            }
            let stem = Path::new(name)
                .file_stem()
                .and_then(|v| v.to_str())
                .unwrap_or_default();
            let mut data = Vec::new();
            archive
                .by_index(e.index)
                .map_err(|err| ArchiveError::Zip(err.to_string()))?
                .read_to_end(&mut data)
                .map_err(|err| ArchiveError::Io(err.to_string()))?;
            let info = parse_ips(&data, stem).map_err(ArchiveError::Incompatible)?;
            ips.push(IpsFile {
                zip_path: e.zip_name.clone(),
                file_name: name.to_string(),
                info,
            });
        } else if !s.is_empty() {
            additional.push(s);
        }
    }

    let ips_build_ids: Vec<String> = ips
        .iter()
        .map(|i| i.info.build_id.to_ascii_uppercase())
        .collect();
    let build_id_compatible = match expected_build_id {
        Some(expected) => ips
            .iter()
            .any(|i| crate::ips::build_id_matches(&i.info.build_id, expected)),
        None => true,
    };

    let structure = PackageStructure {
        outer_root: outer.map(|p| p.to_string_lossy().into_owned()),
        romfs_ub_files: romfs_ub,
        romfs_bdat_jp_files: romfs_bdat_jp,
        ips,
        additional_files: additional,
        executable_entries: executable,
        total_uncompressed: total,
    };

    let reason = if !structure.is_switch2_layout() {
        Some(if structure.romfs_bdat_jp_files > 0 {
            "Switch 1 layout (romfs/bdat/jp) or missing Switch 2 IPS; never install this into the Switch 2 recomp".into()
        } else {
            "missing the Switch 2 romfs/ub BDAT folder or exefs/<build-id>.ips".into()
        })
    } else if !build_id_compatible {
        Some(format!(
            "the IPS targets {:?}, not this dump's main Build ID {}",
            ips_build_ids,
            expected_build_id.unwrap_or("<unknown>")
        ))
    } else {
        None
    };

    Ok(ValidatedPackage {
        archive_sha256,
        archive_bytes,
        structure,
        ips_build_ids,
        build_id_compatible,
        reason,
    })
}

/// Extract the already-validated archive into `dest` and return its inspected structure. Files
/// are written with mode 0644 and directories 0755; no archive file is ever made executable or
/// run. The caller extracts into a staging directory and only then swaps it into `mods/`.
pub fn extract_archive(path: &Path, dest: &Path) -> Result<PackageStructure, ArchiveError> {
    let file = File::open(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| ArchiveError::Zip(e.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;

    fs::create_dir_all(dest).map_err(|e| ArchiveError::Io(e.to_string()))?;
    for e in &entries {
        let Some(rel) = strip_outer(&e.rel, outer.as_deref()) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(rel);
        if e.is_dir {
            fs::create_dir_all(&out).map_err(|err| ArchiveError::Io(err.to_string()))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|err| ArchiveError::Io(err.to_string()))?;
        }
        let mut src = archive
            .by_index(e.index)
            .map_err(|err| ArchiveError::Zip(err.to_string()))?;
        let mut dst = File::create(&out).map_err(|err| ArchiveError::Io(err.to_string()))?;
        io::copy(&mut src, &mut dst).map_err(|err| ArchiveError::Io(err.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out, fs::Permissions::from_mode(0o644));
        }
    }
    Ok(inspect_archive(path, None)?.structure)
}

/// Extract only the `voice_subtitles/*.json` members of an official voice pack archive.
pub fn extract_voice_pack(path: &Path, dest: &Path) -> Result<Vec<(String, String)>, ArchiveError> {
    let file = File::open(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| ArchiveError::Zip(e.to_string()))?;
    let (entries, outer) = collect_entries(&mut archive)?;
    let mut written = Vec::new();
    for e in &entries {
        if e.is_dir {
            continue;
        }
        let Some(rel) = strip_outer(&e.rel, outer.as_deref()) else {
            continue;
        };
        let s = rel.to_string_lossy().replace('\\', "/");
        let Some(name) = s.strip_prefix("voice_subtitles/") else {
            continue;
        };
        if name.contains('/') || !name.to_ascii_lowercase().ends_with(".json") {
            continue;
        }
        let out = dest.join(name);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|err| ArchiveError::Io(err.to_string()))?;
        }
        let mut src = archive
            .by_index(e.index)
            .map_err(|err| ArchiveError::Zip(err.to_string()))?;
        let mut data = Vec::new();
        src.read_to_end(&mut data)
            .map_err(|err| ArchiveError::Io(err.to_string()))?;
        let text = String::from_utf8(data)
            .map_err(|_| ArchiveError::Incompatible(format!("{name} is not UTF-8 JSON")))?;
        fs::write(&out, text.as_bytes()).map_err(|err| ArchiveError::Io(err.to_string()))?;
        written.push((name.to_string(), sha256_hex(text.as_bytes())));
    }
    if written.is_empty() {
        return Err(ArchiveError::Incompatible(
            "the voice pack archive contains no voice_subtitles/*.json".into(),
        ));
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn ips_bytes() -> Vec<u8> {
        let mut out = b"PATCH".to_vec();
        out.extend_from_slice(&[0x00, 0x10, 0x00, 0x00, 0x02, 0xaa, 0xbb]);
        out.extend_from_slice(b"EOF");
        out
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])], dirs: &[&str]) {
        let f = File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for d in dirs {
            z.add_directory(*d, opts).unwrap();
        }
        for (name, data) in entries {
            z.start_file(*name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn accepts_the_real_switch2_structure_and_strips_only_the_outer_folder() {
        let dir = std::env::temp_dir().join(format!("ub-archive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("sw2.zip");
        let ips = ips_bytes();
        write_zip(
            &zip_path,
            &[
                ("Xenoblade 2 Unburger SW2/romfs/ub/a_ms.bdat", b"BDATDATA"),
                (
                    "Xenoblade 2 Unburger SW2/exefs/8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips",
                    &ips,
                ),
                ("Xenoblade 2 Unburger SW2/README.txt", b"note"),
            ],
            &["Xenoblade 2 Unburger SW2/"],
        );
        let p = inspect_archive(
            &zip_path,
            Some("8bef68ed1eebc24bf7278040e63b83f6e417e2e2aabbccddeeff001122334455"),
        )
        .unwrap();
        assert!(p.compatible(), "{:?}", p.reason);
        assert_eq!(p.structure.romfs_ub_files, 1);
        assert_eq!(p.structure.ips.len(), 1);
        assert_eq!(p.structure.additional_files, vec!["README.txt"]);
        let out = dir.join("out");
        extract_archive(&zip_path, &out).unwrap();
        assert!(out.join("romfs/ub/a_ms.bdat").is_file());
        assert!(out
            .join("exefs/8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips")
            .is_file());
        assert!(out.join("README.txt").is_file());
        assert!(!out.join("Xenoblade 2 Unburger SW2").exists());
    }

    #[test]
    fn rejects_the_switch1_layout_even_when_it_contains_bdats() {
        let dir = std::env::temp_dir().join(format!("ub-archive-s1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("sw1.zip");
        write_zip(
            &zip_path,
            &[("Xenoblade 2 Unburger/romfs/bdat/jp/a_ms.bdat", b"BDAT")],
            &["Xenoblade 2 Unburger/"],
        );
        let p = inspect_archive(&zip_path, None).unwrap();
        assert!(!p.compatible());
        assert!(p.reason.unwrap().contains("Switch 1"));
    }

    #[test]
    fn rejects_the_xcx_switch1_layout_with_its_own_mod_bdat_path() {
        let dir = std::env::temp_dir().join(format!("ub-archive-xcx-s1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("xcx-sw1.zip");
        write_zip(
            &zip_path,
            &[
                ("Xenoblade X Unburger/romfs/mod/bdat/jp/a_ms.bdat", b"BDAT"),
                ("Xenoblade X Unburger/exefs/subsdk9", b"code"),
            ],
            &["Xenoblade X Unburger/"],
        );
        let p = inspect_archive(&zip_path, None).unwrap();
        assert!(!p.compatible());
        assert_eq!(p.structure.romfs_bdat_jp_files, 1);
        assert!(p.reason.unwrap().contains("Switch 1"));
    }

    #[test]
    fn rejects_traversal_and_duplicates() {
        let dir = std::env::temp_dir().join(format!("ub-archive-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("bad.zip");
        write_zip(&zip_path, &[("../escape", b"x")], &[]);
        assert!(matches!(
            inspect_archive(&zip_path, None),
            Err(ArchiveError::UnsafePath(_))
        ));
    }

    #[test]
    fn rejects_a_mismatched_ips_build_id() {
        let dir = std::env::temp_dir().join(format!("ub-archive-ips-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("mismatch.zip");
        let ips = ips_bytes();
        write_zip(
            &zip_path,
            &[
                ("root/romfs/ub/a_ms.bdat", b"BDAT"),
                (
                    "root/exefs/DEADBEEFDEADBEEFDEADBEEFDEADBEEFDEADBEEF.ips",
                    &ips,
                ),
            ],
            &["root/"],
        );
        let p = inspect_archive(
            &zip_path,
            Some("8bef68ed1eebc24bf7278040e63b83f6e417e2e2aabbccddeeff001122334455"),
        )
        .unwrap();
        assert!(!p.compatible());
        assert!(p.reason.unwrap().contains("not this dump"));
    }

    #[test]
    fn voice_pack_extraction_keeps_only_json_under_voice_subtitles() {
        let dir = std::env::temp_dir().join(format!("ub-voice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("voice.zip");
        write_zip(
            &zip_path,
            &[
                (
                    "voice_subtitles/unburger_en.json",
                    br#"{"cues":{"voice_1_Play":{"speaker_id":1,"text_full":"x"}}}"#,
                ),
                ("voice_subtitles/README.md", b"readme"),
            ],
            &["voice_subtitles/"],
        );
        let out = dir.join("out");
        let files = extract_voice_pack(&zip_path, &out).unwrap();
        assert_eq!(files.len(), 1);
        assert!(out.join("unburger_en.json").is_file());
        assert!(!out.join("README.md").exists());
    }
}
