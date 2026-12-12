// SPDX-License-Identifier: GPL-3.0-or-later
//! Proton manager tests. Every fixture is synthetic under `/tmp`; no test opens a socket.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha512};

use super::*;
use crate::proton_manager::http::DownloadOutcome;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-proton-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_json() -> &'static str {
    include_str!("../../tests/data/proton-releases.json")
}

fn sha512_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha512::digest(bytes))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    url: String,
    resume_from: u64,
}

struct FakeHttp {
    json: String,
    checksum: String,
    archive: Vec<u8>,
    requests: Arc<Mutex<Vec<Request>>>,
    cancel_after: Option<usize>,
}

impl FakeHttp {
    fn new(json: &str, archive: &[u8]) -> Self {
        Self {
            json: json.to_string(),
            checksum: format!("{}  archive.tar.gz\n", sha512_hex(archive)),
            archive: archive.to_vec(),
            requests: Arc::new(Mutex::new(Vec::new())),
            cancel_after: None,
        }
    }

    fn with_checksum(json: &str, archive: &[u8], checksum: String) -> Self {
        Self {
            json: json.to_string(),
            checksum,
            archive: archive.to_vec(),
            requests: Arc::new(Mutex::new(Vec::new())),
            cancel_after: None,
        }
    }

    fn with_cancel(json: &str, archive: &[u8], after: usize) -> Self {
        Self {
            cancel_after: Some(after),
            ..Self::new(json, archive)
        }
    }

    fn requests(&self) -> Arc<Mutex<Vec<Request>>> {
        Arc::clone(&self.requests)
    }
}

impl HttpTransport for FakeHttp {
    fn get_text(&self, url: &str) -> Result<String, String> {
        if url.contains("/releases") {
            Ok(self.json.clone())
        } else if url.ends_with(".sha512sum") {
            Ok(self.checksum.clone())
        } else {
            Err(format!("unexpected text URL {url}"))
        }
    }

    fn download(
        &self,
        url: &str,
        resume_from: u64,
        destination: &Path,
        progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<DownloadOutcome, String> {
        self.requests.lock().unwrap().push(Request {
            url: url.to_string(),
            resume_from,
        });
        if resume_from as usize > self.archive.len() {
            return Err("resume offset past EOF".into());
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(destination)
            .map_err(|e| e.to_string())?;
        let data = &self.archive[resume_from as usize..];
        let mut written = 0_usize;
        let stop_at = self.cancel_after.unwrap_or(usize::MAX);
        for chunk in data.chunks(7) {
            file.write_all(chunk).map_err(|e| e.to_string())?;
            written += chunk.len();
            let control = progress(DownloadProgress {
                downloaded: resume_from + written as u64,
                total: Some(self.archive.len() as u64),
                resumed: resume_from > 0,
            });
            if control == DownloadControl::Cancel || written >= stop_at {
                let report = DownloadReport {
                    bytes_written: written as u64,
                    total: Some(self.archive.len() as u64),
                    resumed: resume_from > 0,
                };
                return Ok(DownloadOutcome::Cancelled(report));
            }
        }
        file.flush().map_err(|e| e.to_string())?;
        Ok(DownloadOutcome::Complete(DownloadReport {
            bytes_written: written as u64,
            total: Some(self.archive.len() as u64),
            resumed: resume_from > 0,
        }))
    }
}

// ---------------------------------------------------------------------------------------------
// Synthetic tar.gz fixtures
// ---------------------------------------------------------------------------------------------

struct TarEntry {
    name: String,
    data: Vec<u8>,
    kind: u8,
    link: String,
    mode: u32,
}

fn file(name: impl Into<String>, data: &[u8], mode: u32) -> TarEntry {
    TarEntry {
        name: name.into(),
        data: data.to_vec(),
        kind: b'0',
        link: String::new(),
        mode,
    }
}

fn dir(name: impl Into<String>) -> TarEntry {
    TarEntry {
        name: name.into(),
        data: Vec::new(),
        kind: b'5',
        link: String::new(),
        mode: 0o755,
    }
}

fn link(name: impl Into<String>, target: impl Into<String>) -> TarEntry {
    TarEntry {
        name: name.into(),
        data: Vec::new(),
        kind: b'2',
        link: target.into(),
        mode: 0o777,
    }
}

fn hard_link(name: impl Into<String>, target: impl Into<String>) -> TarEntry {
    TarEntry {
        name: name.into(),
        data: Vec::new(),
        kind: b'1',
        link: target.into(),
        mode: 0o644,
    }
}

fn payload_entries(version: &str) -> Vec<TarEntry> {
    vec![
        dir(format!("{version}/")),
        file(
            format!("{version}/proton"),
            b"#!/bin/sh\n# managed GE-Proton fixture\nexit 0\n",
            0o644,
        ),
        file(
            format!("{version}/version"),
            format!("{version}\n").as_bytes(),
            0o644,
        ),
        file(
            format!("{version}/files/bin/wine64"),
            b"fixture-wine",
            0o755,
        ),
    ]
}

fn make_tar_gz(entries: &[TarEntry]) -> Vec<u8> {
    let mut tar = Vec::new();
    for entry in entries {
        let mut header = [0_u8; 512];
        let name = entry.name.as_bytes();
        assert!(name.len() < 100);
        header[..name.len()].copy_from_slice(name);
        write_octal(&mut header[100..108], u64::from(entry.mode));
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], entry.data.len() as u64);
        write_octal(&mut header[136..148], 1_700_000_000);
        header[148..156].fill(b' ');
        header[156] = entry.kind;
        let link = entry.link.as_bytes();
        if link.len() >= 100 {
            panic!("link name too long for the fixture");
        }
        header[157..157 + link.len()].copy_from_slice(link);
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u64 = header.iter().map(|byte| u64::from(*byte)).sum();
        let text = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(text.as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(&entry.data);
        let padding = (512 - entry.data.len() % 512) % 512;
        tar.extend(std::iter::repeat_n(0_u8, padding));
    }
    tar.extend(std::iter::repeat_n(0_u8, 1024));
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&tar).expect("gzip");
    encoder.finish().expect("gzip finish")
}

fn write_octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    assert!(text.len() <= width, "octal value does not fit");
    field[..text.len()].copy_from_slice(text.as_bytes());
}

fn payload_archive(version: &str) -> Vec<u8> {
    make_tar_gz(&payload_entries(version))
}

// ---------------------------------------------------------------------------------------------
// Manager fixtures
// ---------------------------------------------------------------------------------------------

fn xdg(base: &Path) -> XdgRoots {
    XdgRoots::resolve(
        base,
        Some(&base.join("config")),
        Some(&base.join("data")),
        Some(&base.join("cache")),
        Some(&base.join("state")),
    )
}

fn paths(base: &Path) -> ProtonPaths {
    ProtonPaths::new(xdg(base))
}

fn manager(base: &Path, fake: FakeHttp) -> ProtonManager {
    ProtonManager::with_transport(paths(base), Box::new(fake))
}

fn catalog() -> ReleaseCatalog {
    ReleaseCatalog::parse(fixture_json()).expect("fixture parses")
}

fn install_release<'a>(catalog: &'a ReleaseCatalog, version: &str) -> &'a ProtonRelease {
    catalog.find(version).expect("fixture version")
}

fn seed_version(paths: &ProtonPaths, version: &str) -> ManagedVersion {
    let root = paths.runners.join(version);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(root.join("version"), version).unwrap();
    ManagedVersion {
        version: version.into(),
        folder: version.into(),
        url: format!("https://example.invalid/{version}.tar.gz"),
        sha512: "a".repeat(128),
        installed_at: "2026-01-01T00:00:00Z".into(),
        source: SOURCE_GITHUB.into(),
        size: 1,
        archive_name: format!("{version}.tar.gz"),
        release_notes: None,
    }
}

fn seed_manifest(paths: &ProtonPaths, versions: &[&str], active: &str) -> ProtonManifest {
    let mut manifest = ProtonManifest {
        active: Some(active.into()),
        ..Default::default()
    };
    for version in versions {
        manifest.upsert(seed_version(paths, version));
    }
    ProtonManager::new(paths.clone())
        .save_manifest(&manifest)
        .unwrap();
    manifest
}

// ---------------------------------------------------------------------------------------------
// Release selection
// ---------------------------------------------------------------------------------------------

#[test]
fn release_catalog_selects_newest_stable_and_lists_older_versions() {
    let catalog = catalog();
    assert_eq!(catalog.latest_stable().unwrap().version(), "GE-Proton10-1");
    assert_eq!(
        catalog.versions(),
        vec!["GE-Proton10-1", "GE-Proton9-25", "GE-Proton9-9"]
    );
    // The draft, prerelease and missing-checksum releases are never offered.
    assert!(catalog.find("GE-Proton10-2-RC1").is_some());
    assert!(!catalog.versions().iter().any(|v| v.contains("RC")));
    assert!(!catalog.versions().iter().any(|v| v == "GE-Proton11-1"));
    assert!(!catalog.versions().iter().any(|v| v == "GE-Proton9-3"));
    let latest = catalog.latest_stable().unwrap();
    assert_eq!(latest.release_notes(), Some("Newest stable test release."));
    assert_eq!(latest.selected_asset().unwrap().archive.size, 4096);
}

#[test]
fn asset_selection_requires_the_official_pair_and_is_unambiguous() {
    let catalog = catalog();
    let release = catalog.find("GE-Proton9-25").unwrap();
    let selected = release.selected_asset().unwrap();
    assert_eq!(selected.archive.name, "GE-Proton9-25.tar.gz");
    assert_eq!(selected.checksum.name, "GE-Proton9-25.sha512sum");
    assert_eq!(selected.arch, None);

    let no_checksum = catalog.find("GE-Proton9-3").unwrap();
    assert!(matches!(
        no_checksum.selected_asset(),
        Err(ReleaseError::MissingChecksum { .. })
    ));

    let mut ambiguous = release.clone();
    ambiguous.assets.push(release.assets[0].clone());
    assert!(matches!(
        ambiguous.selected_asset(),
        Err(ReleaseError::AmbiguousArchive { .. })
    ));
}

fn release_from_json(json: &str) -> ProtonRelease {
    serde_json::from_str(json).unwrap()
}

#[test]
fn legacy_single_archive_schema_still_selects() {
    let release = release_from_json(
        r#"{
          "tag_name": "GE-Proton10-34",
          "assets": [
            {"name": "GE-Proton10-34.tar.gz", "size": 100, "browser_download_url": "https://example.invalid/a.tar.gz"},
            {"name": "GE-Proton10-34.sha512sum", "size": 160, "browser_download_url": "https://example.invalid/a.sha512sum"}
          ]
        }"#,
    );
    let selected = release
        .selected_asset_for(Some(TargetArch::X86_64))
        .unwrap();
    assert_eq!(selected.archive.name, "GE-Proton10-34.tar.gz");
    assert_eq!(selected.checksum.name, "GE-Proton10-34.sha512sum");
    assert_eq!(selected.arch, None);
}

#[test]
fn dual_arch_schema_picks_the_host_archive_and_its_exact_checksum() {
    let release = release_from_json(
        r#"{
          "tag_name": "GE-Proton11-17",
          "assets": [
            {"name": "GE-Proton11-17-aarch64.sha512sum", "size": 160, "browser_download_url": "https://example.invalid/arm.sha512sum"},
            {"name": "GE-Proton11-17-aarch64.tar.gz", "size": 682545996, "browser_download_url": "https://example.invalid/arm.tar.gz"},
            {"name": "GE-Proton11-17-x86_64.sha512sum", "size": 159, "browser_download_url": "https://example.invalid/x86.sha512sum"},
            {"name": "GE-Proton11-17-x86_64.tar.gz", "size": 598770705, "browser_download_url": "https://example.invalid/x86.tar.gz"}
          ]
        }"#,
    );
    let selected = release
        .selected_asset_for(Some(TargetArch::X86_64))
        .unwrap();
    assert_eq!(selected.archive.name, "GE-Proton11-17-x86_64.tar.gz");
    assert_eq!(selected.archive.size, 598_770_705);
    assert_eq!(selected.checksum.name, "GE-Proton11-17-x86_64.sha512sum");
    assert_eq!(selected.arch, Some(TargetArch::X86_64));

    let arm = release
        .selected_asset_for(Some(TargetArch::Aarch64))
        .unwrap();
    assert_eq!(arm.archive.name, "GE-Proton11-17-aarch64.tar.gz");
    assert_eq!(arm.checksum.name, "GE-Proton11-17-aarch64.sha512sum");
    assert_eq!(arm.arch, Some(TargetArch::Aarch64));
}

#[test]
fn dual_arch_release_falls_back_to_the_legacy_archive_for_the_other_host() {
    let release = release_from_json(
        r#"{
          "tag_name": "GE-Proton11-3",
          "assets": [
            {"name": "GE-Proton11-3-aarch64.tar.gz", "size": 10, "browser_download_url": "https://example.invalid/arm.tar.gz"},
            {"name": "GE-Proton11-3-aarch64.sha512sum", "size": 160, "browser_download_url": "https://example.invalid/arm.sha512sum"},
            {"name": "GE-Proton11-3.tar.gz", "size": 20, "browser_download_url": "https://example.invalid/legacy.tar.gz"},
            {"name": "GE-Proton11-3.sha512sum", "size": 151, "browser_download_url": "https://example.invalid/legacy.sha512sum"}
          ]
        }"#,
    );
    let selected = release
        .selected_asset_for(Some(TargetArch::X86_64))
        .unwrap();
    assert_eq!(selected.archive.name, "GE-Proton11-3.tar.gz");
    assert_eq!(selected.checksum.name, "GE-Proton11-3.sha512sum");
    assert_eq!(selected.arch, None);

    // The aarch64 host still prefers the suffixed archive over the legacy fallback.
    let arm = release
        .selected_asset_for(Some(TargetArch::Aarch64))
        .unwrap();
    assert_eq!(arm.archive.name, "GE-Proton11-3-aarch64.tar.gz");
}

#[test]
fn two_archives_for_the_same_architecture_are_ambiguous() {
    let release = release_from_json(
        r#"{
          "tag_name": "GE-Proton11-17",
          "assets": [
            {"name": "GE-Proton11-17-x86_64.tar.gz", "size": 10, "browser_download_url": "https://example.invalid/a.tar.gz"},
            {"name": "GE-Proton11-17-x86_64.sha512sum", "size": 159, "browser_download_url": "https://example.invalid/a.sha512sum"},
            {"name": "GE-Proton11-17-v2-x86_64.tar.gz", "size": 11, "browser_download_url": "https://example.invalid/b.tar.gz"}
          ]
        }"#,
    );
    assert!(matches!(
        release.selected_asset_for(Some(TargetArch::X86_64)),
        Err(ReleaseError::AmbiguousArchive { .. })
    ));
}

#[test]
fn a_release_with_only_the_other_architecture_is_unsupported_not_guessed() {
    let release = release_from_json(
        r#"{
          "tag_name": "GE-Proton11-99",
          "assets": [
            {"name": "GE-Proton11-99-aarch64.tar.gz", "size": 10, "browser_download_url": "https://example.invalid/arm.tar.gz"},
            {"name": "GE-Proton11-99-aarch64.sha512sum", "size": 160, "browser_download_url": "https://example.invalid/arm.sha512sum"}
          ]
        }"#,
    );
    assert!(matches!(
        release.selected_asset_for(Some(TargetArch::X86_64)),
        Err(ReleaseError::UnsupportedArch { .. })
    ));
}

#[test]
fn host_arch_maps_the_supported_target_names() {
    assert_eq!(TargetArch::parse("x86_64"), Some(TargetArch::X86_64));
    assert_eq!(TargetArch::parse("amd64"), Some(TargetArch::X86_64));
    assert_eq!(TargetArch::parse("aarch64"), Some(TargetArch::Aarch64));
    assert_eq!(TargetArch::parse("arm64"), Some(TargetArch::Aarch64));
    assert_eq!(TargetArch::parse("riscv64"), None);
    assert_eq!(
        TargetArch::from_asset_name("GE-Proton11-17-x86_64.tar.gz"),
        Some(TargetArch::X86_64)
    );
    assert_eq!(
        TargetArch::from_asset_name("GE-Proton11-17-aarch64.tar.gz"),
        Some(TargetArch::Aarch64)
    );
    assert_eq!(TargetArch::from_asset_name("GE-Proton10-34.tar.gz"), None);
    // The live host is x86_64 here; the mapping must not be hard-coded to a release tag.
    assert_eq!(
        TargetArch::host(),
        TargetArch::parse(std::env::consts::ARCH)
    );
}

#[test]
fn sha512sum_parser_accepts_binary_marker_and_rejects_short_hashes() {
    let hash = "a".repeat(128);
    let (parsed, name) = parse_sha512sum(&format!("{hash}  *GE-Proton9-25.tar.gz\n")).unwrap();
    assert_eq!(parsed, hash);
    assert_eq!(name.as_deref(), Some("GE-Proton9-25.tar.gz"));
    assert!(matches!(
        parse_sha512sum("deadbeef  file\n"),
        Err(ReleaseError::ChecksumFormat)
    ));
}

#[test]
fn sha512_verification_matches_a_known_digest() {
    let temp = TempDir::new("sha512");
    let file = temp.path().join("archive");
    fs::write(&file, b"proton fixture").unwrap();
    let expected = sha512_hex(b"proton fixture");
    assert_eq!(verify_sha512_file(&file).unwrap(), expected);
    fs::write(&file, b"tampered").unwrap();
    assert_ne!(verify_sha512_file(&file).unwrap(), expected);
}

#[test]
fn version_key_orders_numeric_tags_not_lexicographically() {
    assert!(version_key("GE-Proton10-1") > version_key("GE-Proton9-25"));
    assert!(version_key("GE-Proton9-25") > version_key("GE-Proton9-9"));
    assert!(version_key("GE-Proton9-25") > version_key("GE-Proton"));
}

// ---------------------------------------------------------------------------------------------
// Archive safety
// ---------------------------------------------------------------------------------------------

#[test]
fn tar_path_traversal_is_rejected_before_anything_is_written_outside() {
    let temp = TempDir::new("traversal");
    let archive = temp.path().join("evil.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[file("../escape.txt", b"owned", 0o644)]),
    )
    .unwrap();
    let staging = temp.path().join("staging");
    let error = extract_tar_gz(&archive, &staging).unwrap_err();
    assert!(matches!(error, ArchiveError::Traversal { .. }));
    assert!(!temp.path().join("escape.txt").exists());
}

#[test]
fn absolute_tar_paths_are_rejected() {
    let temp = TempDir::new("absolute");
    let archive = temp.path().join("evil.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[file("/etc/xc2-owned", b"owned", 0o644)]),
    )
    .unwrap();
    let error = extract_tar_gz(&archive, &temp.path().join("staging")).unwrap_err();
    assert!(matches!(error, ArchiveError::Traversal { .. }));
}

#[test]
fn symlink_escape_is_rejected() {
    let temp = TempDir::new("symlink");
    let archive = temp.path().join("evil.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[dir("GE-Proton/"), link("GE-Proton/proton", "/bin/sh")]),
    )
    .unwrap();
    let error = extract_tar_gz(&archive, &temp.path().join("staging")).unwrap_err();
    assert!(matches!(error, ArchiveError::LinkEscape { .. }));
}

#[test]
fn internal_symlinks_are_extracted_and_keep_the_exec_bit() {
    let temp = TempDir::new("symlink-ok");
    let archive = temp.path().join("ok.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[
            dir("GE-Proton/"),
            dir("GE-Proton/files/"),
            dir("GE-Proton/files/lib/"),
            file(
                "GE-Proton/files/lib/libavcodec.so.62.28.100",
                b"library",
                0o755,
            ),
            link(
                "GE-Proton/files/lib/libavcodec.so.62",
                "libavcodec.so.62.28.100",
            ),
            link("GE-Proton/files/lib/libavcodec.so", "libavcodec.so.62"),
            link("GE-Proton/files/bin/msidb", "wine"),
            file("GE-Proton/files/bin/wine", b"wine", 0o755),
            file("GE-Proton/proton", b"#!/bin/sh\nexit 0\n", 0o644),
            file("GE-Proton/version", b"GE-Proton11-17\n", 0o644),
        ]),
    )
    .unwrap();
    let staging = temp.path().join("staging");
    extract_tar_gz(&archive, &staging).unwrap();
    let payload = validate_payload_tree(&staging).unwrap();
    let lib = payload.join("files/lib");
    assert!(lib.join("libavcodec.so.62").is_symlink());
    assert_eq!(
        fs::read_link(lib.join("libavcodec.so.62")).unwrap(),
        PathBuf::from("libavcodec.so.62.28.100")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(lib.join("libavcodec.so.62.28.100"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
    }
}

#[test]
fn symlink_that_climbs_out_of_the_staging_root_is_rejected() {
    let temp = TempDir::new("symlink-dotdot");
    let archive = temp.path().join("evil.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[dir("GE-Proton/"), link("GE-Proton/proton", "../../outside")]),
    )
    .unwrap();
    let error = extract_tar_gz(&archive, &temp.path().join("staging")).unwrap_err();
    assert!(matches!(error, ArchiveError::LinkEscape { .. }));
}

#[test]
fn symlink_chain_that_leaves_the_root_is_rejected_by_the_post_walk() {
    let temp = TempDir::new("symlink-chain");
    let archive = temp.path().join("evil.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[
            dir("GE-Proton/"),
            dir("GE-Proton/files/"),
            link("GE-Proton/files/inner", "../../outside"),
            link("GE-Proton/files/outer", "inner"),
            file("GE-Proton/proton", b"#!/bin/sh\nexit 0\n", 0o644),
            file("GE-Proton/version", b"GE-Proton11-17\n", 0o644),
        ]),
    )
    .unwrap();
    let staging = temp.path().join("staging");
    extract_tar_gz(&archive, &staging).unwrap();
    let error = validate_payload_tree(&staging).unwrap_err();
    assert!(matches!(error, ArchiveError::LinkEscape { .. }));
}

#[test]
fn hard_links_are_rejected_when_they_point_outside() {
    let temp = TempDir::new("hardlink");
    let archive = temp.path().join("evil.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[hard_link("GE-Proton/proton", "/bin/sh")]),
    )
    .unwrap();
    let error = extract_tar_gz(&archive, &temp.path().join("staging")).unwrap_err();
    assert!(matches!(error, ArchiveError::HardLink { .. }));
}

#[test]
fn internal_hard_links_are_allowed() {
    let temp = TempDir::new("hardlink-ok");
    let archive = temp.path().join("ok.tar.gz");
    fs::write(
        &archive,
        make_tar_gz(&[
            dir("GE-Proton/"),
            file("GE-Proton/version", b"GE-Proton11-17\n", 0o644),
            file("GE-Proton/proton", b"#!/bin/sh\nexit 0\n", 0o755),
            hard_link("GE-Proton/proton-copy", "GE-Proton/proton"),
        ]),
    )
    .unwrap();
    let staging = temp.path().join("staging");
    extract_tar_gz(&archive, &staging).unwrap();
    let payload = validate_payload_tree(&staging).unwrap();
    assert!(payload.join("proton-copy").is_file());
}

#[test]
fn payload_structure_is_validated_and_proton_is_made_executable() {
    let temp = TempDir::new("payload");
    let archive = temp.path().join("GE-Proton9-25.tar.gz");
    fs::write(&archive, payload_archive("GE-Proton9-25")).unwrap();
    let staging = temp.path().join("staging");
    extract_tar_gz(&archive, &staging).unwrap();
    let payload = validate_payload_tree(&staging).unwrap();
    assert!(payload.ends_with("GE-Proton9-25"));
    assert!(payload.join("version").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(payload.join("proton"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
    }

    let missing = temp.path().join("missing");
    fs::create_dir_all(missing.join("GE-Proton9-25")).unwrap();
    fs::write(missing.join("GE-Proton9-25/proton"), b"x").unwrap();
    assert!(matches!(
        validate_payload_tree(&missing),
        Err(ArchiveError::MissingPayload { .. })
    ));
}

#[test]
fn disk_space_is_checked_before_download() {
    let temp = TempDir::new("space");
    assert!(available_bytes(temp.path()).unwrap() > 0);
    assert_eq!(required_download_space(1024), 3072 + 64 * 1024 * 1024);
    assert!(matches!(
        ensure_disk_space(temp.path(), u64::MAX),
        Err(ArchiveError::InsufficientSpace { .. })
    ));
}

// ---------------------------------------------------------------------------------------------
// Install / manifest / resume / cancel
// ---------------------------------------------------------------------------------------------

#[test]
fn install_writes_runner_manifest_and_provenance() {
    let temp = TempDir::new("install");
    let archive = payload_archive("GE-Proton9-25");
    let fake = FakeHttp::new(fixture_json(), &archive);
    let requests = fake.requests();
    let manager = manager(temp.path(), fake);
    let catalog = catalog();
    let installed = manager
        .install_release(
            install_release(&catalog, "GE-Proton9-25"),
            &InstallOptions::default(),
            &mut |_| DownloadControl::Continue,
        )
        .unwrap();

    let expected = sha512_hex(&archive);
    assert_eq!(installed.sha512, expected);
    assert_eq!(installed.version, "GE-Proton9-25");
    assert_eq!(installed.source, SOURCE_GITHUB);
    assert_eq!(
        installed.url,
        "https://example.invalid/GE-Proton9-25.tar.gz"
    );
    assert!(installed.installed_at.starts_with("20"));
    assert!(manager
        .paths()
        .runners
        .join("GE-Proton9-25/proton")
        .is_file());
    assert!(manager
        .paths()
        .runners
        .join("GE-Proton9-25/version")
        .is_file());

    let manifest = manager.load_manifest().unwrap();
    assert_eq!(manifest.schema, MANIFEST_SCHEMA);
    assert_eq!(manifest.active.as_deref(), Some("GE-Proton9-25"));
    let recorded = manifest.find("GE-Proton9-25").unwrap();
    assert_eq!(recorded.sha512, expected);
    assert_eq!(recorded.size, archive.len() as u64);
    assert_eq!(recorded.archive_name, "GE-Proton9-25.tar.gz");
    assert_eq!(
        recorded.release_notes.as_deref(),
        Some("Older stable test release.")
    );
    assert_eq!(
        manager.active_version().unwrap().as_deref(),
        Some("GE-Proton9-25")
    );
    assert_eq!(
        manager.active_or_latest_runner().unwrap().unwrap(),
        manager.paths().runners.join("GE-Proton9-25/proton")
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(!manager.paths().manifest.with_extension("json.tmp").exists());
    // A successful install must not leave extraction debris behind in `.staging`.
    assert_eq!(
        fs::read_dir(&manager.paths().staging)
            .map(|entries| entries.count())
            .unwrap_or(0),
        0
    );
}

#[test]
fn checksum_mismatch_leaves_the_existing_installation_untouched() {
    let temp = TempDir::new("mismatch");
    let old_archive = payload_archive("GE-Proton9-25");
    let first = manager(temp.path(), FakeHttp::new(fixture_json(), &old_archive));
    let catalog = catalog();
    first
        .install_release(
            install_release(&catalog, "GE-Proton9-25"),
            &InstallOptions::default(),
            &mut |_| DownloadControl::Continue,
        )
        .unwrap();
    let before = first.load_manifest().unwrap();
    let runner_before = fs::read(first.paths().runners.join("GE-Proton9-25/proton")).unwrap();

    let new_archive = payload_archive("GE-Proton10-1");
    let bad = FakeHttp::with_checksum(
        fixture_json(),
        &new_archive,
        format!("{}  GE-Proton10-1.tar.gz\n", "0".repeat(128)),
    );
    let second = ProtonManager::with_transport(first.paths().clone(), Box::new(bad));
    let error = second
        .install_release(
            install_release(&catalog, "GE-Proton10-1"),
            &InstallOptions::default(),
            &mut |_| DownloadControl::Continue,
        )
        .unwrap_err();
    assert!(matches!(error, ManagerError::ChecksumMismatch { .. }));
    assert!(!second.paths().runners.join("GE-Proton10-1").exists());
    assert_eq!(second.load_manifest().unwrap(), before);
    assert_eq!(
        fs::read(second.paths().runners.join("GE-Proton9-25/proton")).unwrap(),
        runner_before
    );
    assert_eq!(
        second.active_version().unwrap().as_deref(),
        Some("GE-Proton9-25")
    );
}

#[test]
fn partial_download_is_resumed_from_its_offset() {
    let temp = TempDir::new("resume");
    let archive = payload_archive("GE-Proton9-25");
    let paths = paths(temp.path());
    fs::create_dir_all(&paths.downloads).unwrap();
    let part = paths.downloads.join("GE-Proton9-25.tar.gz.part");
    fs::write(&part, &archive[..10]).unwrap();

    let fake = FakeHttp::new(fixture_json(), &archive);
    let requests = fake.requests();
    let manager = ProtonManager::with_transport(paths.clone(), Box::new(fake));
    manager
        .install_release(
            install_release(&catalog(), "GE-Proton9-25"),
            &InstallOptions::default(),
            &mut |_| DownloadControl::Continue,
        )
        .unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].resume_from, 10);
    assert!(!part.exists());
    assert!(paths.runners.join("GE-Proton9-25/proton").is_file());
}

#[test]
fn cancellation_keeps_the_partial_file_and_installs_nothing() {
    let temp = TempDir::new("cancel");
    let archive = payload_archive("GE-Proton9-25");
    let fake = FakeHttp::with_cancel(fixture_json(), &archive, 7);
    let manager = manager(temp.path(), fake);
    let error = manager
        .install_release(
            install_release(&catalog(), "GE-Proton9-25"),
            &InstallOptions::default(),
            &mut |_| DownloadControl::Continue,
        )
        .unwrap_err();
    assert!(matches!(error, ManagerError::Cancelled));
    let part = manager.paths().downloads.join("GE-Proton9-25.tar.gz.part");
    assert!(part.is_file());
    assert_eq!(fs::metadata(part).unwrap().len(), 7);
    assert!(!manager.paths().runners.join("GE-Proton9-25").exists());
    assert!(manager.load_manifest().unwrap().versions.is_empty());
}

#[test]
fn manifest_round_trips_and_rejects_corruption() {
    let temp = TempDir::new("manifest");
    let paths = paths(temp.path());
    let manager = ProtonManager::new(paths.clone());
    let manifest = seed_manifest(&paths, &["GE-Proton9-25"], "GE-Proton9-25");
    let read = manager.load_manifest().unwrap();
    assert_eq!(read, manifest);
    assert_eq!(read.updated_at.len(), 20);

    fs::write(&paths.manifest, b"{not json").unwrap();
    assert!(matches!(
        manager.load_manifest(),
        Err(ManagerError::Manifest(_))
    ));
}

// ---------------------------------------------------------------------------------------------
// Switching / rollback / removal / policy
// ---------------------------------------------------------------------------------------------

#[test]
fn switching_requires_consent_and_is_blocked_during_a_game() {
    let temp = TempDir::new("switch");
    let paths = paths(temp.path());
    let manager = ProtonManager::new(paths.clone());
    seed_manifest(&paths, &["GE-Proton9-9", "GE-Proton9-25"], "GE-Proton9-9");

    assert!(matches!(
        manager.switch_active("GE-Proton9-25", SwitchConsent::denied()),
        Err(ManagerError::ConsentRequired(_))
    ));
    assert!(matches!(
        manager.switch_active("GE-Proton9-25", SwitchConsent::during_game()),
        Err(ManagerError::VersionRunning(_))
    ));
    assert!(matches!(
        manager.switch_active("GE-Proton9-25", SwitchConsent::granted_during_game()),
        Err(ManagerError::VersionRunning(_))
    ));
    assert_eq!(
        manager.active_version().unwrap().as_deref(),
        Some("GE-Proton9-9")
    );

    let outcome = manager
        .switch_active("GE-Proton9-25", SwitchConsent::granted())
        .unwrap();
    assert_eq!(outcome.previous.as_deref(), Some("GE-Proton9-9"));
    assert_eq!(outcome.active, "GE-Proton9-25");
    let manifest = manager.load_manifest().unwrap();
    assert_eq!(manifest.active.as_deref(), Some("GE-Proton9-25"));
    assert_eq!(manifest.previous.as_deref(), Some("GE-Proton9-9"));
}

#[test]
fn rollback_restores_the_previous_version_with_consent() {
    let temp = TempDir::new("rollback");
    let paths = paths(temp.path());
    let manager = ProtonManager::new(paths.clone());
    seed_manifest(&paths, &["GE-Proton9-9", "GE-Proton9-25"], "GE-Proton9-9");
    manager
        .switch_active("GE-Proton9-25", SwitchConsent::granted())
        .unwrap();

    assert!(matches!(
        manager.rollback(SwitchConsent::denied()),
        Err(ManagerError::ConsentRequired(_))
    ));
    let outcome = manager.rollback(SwitchConsent::granted()).unwrap();
    assert_eq!(outcome.active, "GE-Proton9-9");
    assert_eq!(outcome.previous.as_deref(), Some("GE-Proton9-25"));
    assert_eq!(
        manager.active_version().unwrap().as_deref(),
        Some("GE-Proton9-9")
    );
}

#[test]
fn active_versions_cannot_be_removed_and_prune_keeps_the_rollback_target() {
    let temp = TempDir::new("remove");
    let paths = paths(temp.path());
    let manager = ProtonManager::new(paths.clone());
    seed_manifest(
        &paths,
        &["GE-Proton9-9", "GE-Proton9-25", "GE-Proton10-1"],
        "GE-Proton9-25",
    );
    let mut manifest = manager.load_manifest().unwrap();
    manifest.previous = Some("GE-Proton9-9".into());
    manager.save_manifest(&manifest).unwrap();

    assert!(matches!(
        manager.remove_version("GE-Proton9-25", false),
        Err(ManagerError::ActiveVersion(_))
    ));
    assert!(matches!(
        manager.remove_version("GE-Proton10-1", true),
        Err(ManagerError::VersionRunning(_))
    ));
    assert_eq!(manager.prune_unused(false).unwrap(), vec!["GE-Proton10-1"]);
    assert!(!paths.runners.join("GE-Proton10-1").exists());
    assert!(paths.runners.join("GE-Proton9-9").exists());
    assert!(paths.runners.join("GE-Proton9-25").exists());
}

#[test]
fn update_policy_modes_follow_the_spec() {
    assert_eq!(
        update_decision(UpdateMode::Manual, Some("a"), Some("b"), false),
        UpdateDecision::UpToDate
    );
    assert_eq!(
        update_decision(UpdateMode::Notify, Some("a"), Some("b"), false),
        UpdateDecision::Notify {
            available: "b".into()
        }
    );
    assert_eq!(
        update_decision(UpdateMode::Automatic, Some("a"), Some("b"), true),
        UpdateDecision::BlockedByGame {
            available: "b".into()
        }
    );
    assert_eq!(
        update_decision(UpdateMode::Automatic, Some("a"), Some("b"), false),
        UpdateDecision::AutoInstall {
            available: "b".into()
        }
    );
    assert_eq!(
        update_decision(UpdateMode::Automatic, Some("b"), Some("b"), false),
        UpdateDecision::UpToDate
    );
    assert!(can_switch(SwitchConsent::granted(), Some("a"), "b"));
    assert!(!can_switch(SwitchConsent::denied(), Some("a"), "b"));
    assert!(!can_switch(
        SwitchConsent::granted_during_game(),
        Some("a"),
        "b"
    ));
    assert!(!can_switch(SwitchConsent::granted(), Some("b"), "b"));
}

// ---------------------------------------------------------------------------------------------
// XDG and external discovery
// ---------------------------------------------------------------------------------------------

#[test]
fn xdg_roots_use_defaults_and_a_managed_override() {
    let home = Path::new("/home/test");
    let roots = XdgRoots::resolve(home, None, None, None, None);
    assert_eq!(roots.config, home.join(".config"));
    assert_eq!(roots.data, home.join(".local/share"));
    assert_eq!(roots.cache, home.join(".cache"));
    assert_eq!(roots.state, home.join(".local/state"));
    assert_eq!(
        roots.managed_proton_root(),
        home.join(".local/share/xenoblade-launcher/proton")
    );

    let paths = ProtonPaths::with_managed_root(roots, "/opt/xc2/proton");
    assert_eq!(paths.managed_root, PathBuf::from("/opt/xc2/proton"));
    assert_eq!(
        paths.manifest,
        PathBuf::from("/opt/xc2/proton/manifest.json")
    );
    assert_eq!(
        paths.downloads,
        home.join(".cache/xenoblade-launcher/proton/downloads")
    );
}

#[test]
fn legacy_launcher_dirs_are_copied_verified_and_kept() {
    let temp = TempDir::new("launcher-migration");
    let home = temp.path().join("home");
    std::fs::create_dir_all(home.join(".local/share/xc2-launcher/proton/GE-Proton/")).unwrap();
    std::fs::write(
        home.join(".local/share/xc2-launcher/proton/manifest.json"),
        b"{\"version\":1}",
    )
    .unwrap();
    std::fs::create_dir_all(home.join(".config/xc2-launcher")).unwrap();
    std::fs::write(
        home.join(".config/xc2-launcher/launcher.json"),
        b"{\"version\":1}",
    )
    .unwrap();

    let roots = XdgRoots::resolve(&home, None, None, None, None);
    let outcomes = roots.migrate_legacy_launcher_dirs();
    assert!(outcomes
        .iter()
        .any(|migration| matches!(migration.status, LauncherMigrationStatus::Copied { .. })));
    assert_eq!(
        std::fs::read(home.join(".local/share/xenoblade-launcher/proton/manifest.json")).unwrap(),
        b"{\"version\":1}"
    );
    assert!(home
        .join(".local/share/xenoblade-launcher/proton/GE-Proton")
        .is_dir());
    assert_eq!(
        std::fs::read(home.join(".config/xenoblade-launcher/launcher.json")).unwrap(),
        b"{\"version\":1}"
    );
    // The old tree is never deleted.
    assert!(home
        .join(".local/share/xc2-launcher/proton/manifest.json")
        .is_file());
    assert!(home.join(".config/xc2-launcher/launcher.json").is_file());

    // A second call never merges or overwrites an existing canonical tree.
    let second = roots.migrate_legacy_launcher_dirs();
    assert!(second
        .iter()
        .all(|migration| migration.status == LauncherMigrationStatus::TargetExists));
}

#[test]
fn external_runners_are_discovered_read_only_by_flavor() {
    let temp = TempDir::new("external");
    let home = temp.path().join("home");
    let comp = home.join(".local/share/Steam/compatibilitytools.d");
    let steam = home.join(".local/share/Steam");
    let umu = home.join(".local/share/umu/steamrt64");
    let custom = temp.path().join("custom/GE-Proton-custom");
    for version in ["GE-Proton9-25", "Proton-CachyOS-1", "UMU-Proton-9-1"] {
        let dir = comp.join(version);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("proton"), b"#!/bin/sh\n").unwrap();
        fs::write(dir.join("version"), version).unwrap();
    }
    let steam_proton = steam.join("steamapps/common/Proton Experimental");
    fs::create_dir_all(&steam_proton).unwrap();
    fs::write(steam_proton.join("proton"), b"#!/bin/sh\n").unwrap();
    fs::write(steam_proton.join("version"), b"Proton Experimental\n").unwrap();
    let umu_dir = umu.join("umu-proton-9-1");
    fs::create_dir_all(&umu_dir).unwrap();
    fs::write(umu_dir.join("proton"), b"#!/bin/sh\n").unwrap();
    fs::write(umu_dir.join("version"), b"umu-proton-9-1\n").unwrap();
    fs::create_dir_all(&custom).unwrap();
    fs::write(custom.join("proton"), b"#!/bin/sh\n").unwrap();
    fs::write(custom.join("version"), b"custom-1\n").unwrap();

    let roots = ExternalScanRoots {
        home: Some(home.clone()),
        steam_roots: vec![steam],
        compatibility_dirs: vec![comp],
        umu_roots: vec![umu],
        custom_paths: vec![custom],
    };
    let found = discover_external(&roots);
    let flavors: Vec<ProtonFlavor> = found.iter().map(|p| p.flavor).collect();
    assert!(flavors.contains(&ProtonFlavor::GeProton));
    assert!(flavors.contains(&ProtonFlavor::ProtonCachyOs));
    assert!(flavors.contains(&ProtonFlavor::UmuProton));
    assert!(flavors.contains(&ProtonFlavor::SteamProton));
    assert!(flavors.contains(&ProtonFlavor::Custom));
    assert!(found.iter().all(ExternalProton::is_read_only));
    assert!(found
        .iter()
        .any(|p| p.version == "Proton Experimental" && p.flavor == ProtonFlavor::SteamProton));
    assert!(found.iter().any(|p| p.version == "custom-1"));
}

#[test]
fn external_use_plan_is_read_only_and_exports_the_expected_environment() {
    let runner = ExternalProton {
        flavor: ProtonFlavor::GeProton,
        version: "GE-Proton9-25".into(),
        path: PathBuf::from("/games/GE-Proton9-25"),
        source: "compatibilitytools.d".into(),
    };
    assert!(runner.is_read_only());
    let plan = runner.use_plan(Path::new("/data/prefix"), Path::new("/data/wine"));
    assert!(plan.read_only);
    assert_eq!(plan.note, EXTERNAL_READ_ONLY_NOTE);
    let env = plan.environment();
    assert!(env.contains(&("PROTONPATH".into(), "/games/GE-Proton9-25".to_string())));
    assert!(env.contains(&("STEAM_COMPAT_DATA_PATH".into(), "/data/prefix".to_string())));
    assert!(env.contains(&("WINEPREFIX".into(), "/data/wine".to_string())));
}

#[test]
fn external_name_classification_is_conservative() {
    assert_eq!(classify("GE-Proton9-25"), ProtonFlavor::GeProton);
    assert_eq!(classify("Proton-CachyOS-9-1"), ProtonFlavor::ProtonCachyOs);
    assert_eq!(classify("UMU-Proton-9-1"), ProtonFlavor::UmuProton);
    assert_eq!(classify("Proton Experimental"), ProtonFlavor::SteamProton);
    assert_eq!(classify("some-random-build"), ProtonFlavor::Custom);
}

#[test]
fn timestamps_are_rfc3339_utc() {
    assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_unix_utc(1_700_000_000), "2023-11-14T22:13:20Z");
}

// ---------------------------------------------------------------------------------------------
// Background session
// ---------------------------------------------------------------------------------------------

use super::session::{ProtonConsent, ProtonInstallSession, ProtonRunState};

#[test]
fn proton_session_fetch_lists_stable_releases_and_selects_the_latest() {
    let temp = TempDir::new("session-fetch");
    let fake = FakeHttp::new(fixture_json(), &payload_archive("GE-Proton9-25"));
    let mut session =
        ProtonInstallSession::with_injected_transport(paths(temp.path()), Box::new(fake));
    assert!(session.fetch());
    let snapshot = session.wait();
    assert_eq!(snapshot.state, ProtonRunState::Done, "{:?}", snapshot.error);
    assert!(!snapshot.running);
    let versions: Vec<&str> = snapshot
        .releases
        .iter()
        .map(|release| release.version())
        .collect();
    assert_eq!(versions, ["GE-Proton10-1", "GE-Proton9-25", "GE-Proton9-9"]);
    assert_eq!(snapshot.selected_version.as_deref(), Some("GE-Proton10-1"));
    assert!(snapshot.fraction() == 0.0);
    assert!(snapshot.selected_release().is_some());
}

#[test]
fn proton_session_install_verifies_sha_and_updates_the_manifest() {
    let temp = TempDir::new("session-install");
    let archive = payload_archive("GE-Proton10-1");
    let fake = FakeHttp::new(fixture_json(), &archive);
    let mut session =
        ProtonInstallSession::with_injected_transport(paths(temp.path()), Box::new(fake));
    assert!(session.fetch());
    let fetched = session.wait();
    assert_eq!(fetched.state, ProtonRunState::Done);
    assert!(session.install_with_consent("GE-Proton10-1", ProtonConsent::granted()));
    let snapshot = session.wait();
    assert_eq!(snapshot.state, ProtonRunState::Done, "{:?}", snapshot.error);
    let installed = snapshot.installed.clone().expect("an installed version");
    assert_eq!(installed.version, "GE-Proton10-1");
    assert_eq!(installed.sha512, sha512_hex(&archive));
    assert_eq!(snapshot.manifest.active.as_deref(), Some("GE-Proton10-1"));
    assert!(snapshot.manifest.find("GE-Proton10-1").is_some());
    assert!(session_proton_runner(temp.path(), "GE-Proton10-1").is_file());
    assert!(snapshot.total.unwrap_or(0) > 0);
    assert!(snapshot.fraction() >= 0.99, "{}", snapshot.fraction());
}

fn session_proton_runner(base: &Path, version: &str) -> PathBuf {
    paths(base).runners.join(version).join("proton")
}

#[test]
fn proton_session_install_without_consent_never_starts_work() {
    let temp = TempDir::new("session-consent");
    let fake = FakeHttp::new(fixture_json(), &payload_archive("GE-Proton10-1"));
    let mut session =
        ProtonInstallSession::with_injected_transport(paths(temp.path()), Box::new(fake));
    assert!(session.fetch());
    let _ = session.wait();
    assert!(!session.install_with_consent("GE-Proton10-1", ProtonConsent::denied()));
    let snapshot = session.snapshot();
    assert_eq!(snapshot.state, ProtonRunState::Failed);
    assert!(snapshot
        .error
        .unwrap()
        .contains("requires explicit consent"));
    assert!(!session_proton_runner(temp.path(), "GE-Proton10-1").exists());
}

#[test]
fn proton_session_install_is_blocked_while_a_game_runs() {
    let temp = TempDir::new("session-running");
    let fake = FakeHttp::new(fixture_json(), &payload_archive("GE-Proton10-1"));
    let mut session =
        ProtonInstallSession::with_injected_transport(paths(temp.path()), Box::new(fake));
    assert!(session.fetch());
    let _ = session.wait();
    let consent = ProtonConsent::granted().with_game_running(true);
    assert!(!session.install_with_consent("GE-Proton10-1", consent));
    let snapshot = session.snapshot();
    assert_eq!(snapshot.state, ProtonRunState::Failed);
    assert!(snapshot.error.unwrap().contains("game is running"));
    assert!(!session_proton_runner(temp.path(), "GE-Proton10-1").exists());
}

#[test]
fn proton_session_cancel_keeps_the_manifest_and_installed_tree_unchanged() {
    let temp = TempDir::new("session-cancel");
    let archive = payload_archive("GE-Proton10-1");
    let fake = FakeHttp::with_cancel(fixture_json(), &archive, 10);
    let mut session =
        ProtonInstallSession::with_injected_transport(paths(temp.path()), Box::new(fake));
    assert!(session.fetch());
    let _ = session.wait();
    assert!(session.install_with_consent("GE-Proton10-1", ProtonConsent::granted()));
    let snapshot = session.wait();
    assert_eq!(
        snapshot.state,
        ProtonRunState::Cancelled,
        "{:?}",
        snapshot.error
    );
    assert!(snapshot.installed.is_none());
    assert!(snapshot.manifest.active.is_none());
    assert!(snapshot.manifest.find("GE-Proton10-1").is_none());
    assert!(!session_proton_runner(temp.path(), "GE-Proton10-1").exists());
}

#[test]
fn proton_session_unknown_release_fails_with_a_concrete_reason() {
    let temp = TempDir::new("session-unknown");
    let fake = FakeHttp::new(fixture_json(), &payload_archive("GE-Proton10-1"));
    let mut session =
        ProtonInstallSession::with_injected_transport(paths(temp.path()), Box::new(fake));
    assert!(session.fetch());
    let _ = session.wait();
    assert!(!session.install_with_consent("GE-Proton99-99", ProtonConsent::granted()));
    let snapshot = session.snapshot();
    assert_eq!(snapshot.state, ProtonRunState::Failed);
    assert!(snapshot
        .error
        .unwrap()
        .contains("not in the fetched catalog"));
}
