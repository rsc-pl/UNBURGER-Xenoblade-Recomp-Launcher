// SPDX-License-Identifier: GPL-3.0-or-later
//! Live GE-Proton install probe.
//!
//! This test is `#[ignore]`d because it reads a real ~600 MB archive from the workspace rather
//! than a `/tmp` fixture. It never opens a socket: a `LocalTransport` serves the archive and its
//! `.sha512sum` from the paths in the environment.
//!
//! Run explicitly:
//!
//! ```text
//! XC2_GE_ARCHIVE=.../GE-Proton11-17-x86_64.tar.gz \
//! XC2_GE_CHECKSUM=.../GE-Proton11-17-x86_64.sha512sum \
//! XC2_GE_TEST_ROOT=<prepared Proton install> \
//! cargo test -p launcher-core --offline --test real_ge_proton -- --ignored --nocapture
//! ```

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use launcher_core::proton_manager::http::{
    DownloadControl, DownloadOutcome, DownloadProgress, DownloadReport, HttpTransport,
};
use launcher_core::proton_manager::{
    active_runner_from_root, parse_sha512sum, verify_sha512_file, InstallOptions, ProtonManager,
    ProtonPaths, ProtonRelease, SwitchConsent, TargetArch, XdgRoots,
};

struct LocalTransport {
    archive: PathBuf,
    checksum: String,
}

impl HttpTransport for LocalTransport {
    fn get_text(&self, url: &str) -> Result<String, String> {
        if url.ends_with(".sha512sum") {
            Ok(self.checksum.clone())
        } else {
            Err(format!("unexpected text URL {url}"))
        }
    }

    fn download(
        &self,
        _url: &str,
        resume_from: u64,
        destination: &Path,
        progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<DownloadOutcome, String> {
        let mut source = fs::File::open(&self.archive).map_err(|e| e.to_string())?;
        let total = source.metadata().map_err(|e| e.to_string())?.len();
        if resume_from > 0 {
            io::copy(
                &mut std::io::Read::by_ref(&mut source).take(resume_from),
                &mut io::sink(),
            )
            .map_err(|e| e.to_string())?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(destination)
            .map_err(|e| e.to_string())?;
        let mut written = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = source.read(&mut buffer).map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
            written += read as u64;
            if progress(DownloadProgress {
                downloaded: written,
                total: Some(total),
                resumed: false,
            }) == DownloadControl::Cancel
            {
                return Ok(DownloadOutcome::Cancelled(DownloadReport {
                    bytes_written: written,
                    total: Some(total),
                    resumed: false,
                }));
            }
        }
        Ok(DownloadOutcome::Complete(DownloadReport {
            bytes_written: written,
            total: Some(total),
            resumed: false,
        }))
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

#[test]
#[ignore = "live install probe; requires a real GE-Proton archive"]
fn ge_proton_11_17_real_archive_installs_switches_and_reinstalls_idempotently() {
    let (archive, checksum_path, root) = (
        env_path("XC2_GE_ARCHIVE").expect("set XC2_GE_ARCHIVE to the real GE-Proton archive"),
        env_path("XC2_GE_CHECKSUM").expect("set XC2_GE_CHECKSUM to its .sha512sum file"),
        env_path("XC2_GE_TEST_ROOT").expect("set XC2_GE_TEST_ROOT to a writable task directory"),
    );
    let checksum = fs::read_to_string(&checksum_path).expect("read checksum");
    let (expected_hash, _) = parse_sha512sum(&checksum).expect("parse checksum");
    assert_eq!(
        verify_sha512_file(&archive).expect("hash archive"),
        expected_hash,
        "the archive on disk must match its official .sha512sum"
    );

    let roots = XdgRoots::resolve(
        &root,
        Some(&root.join("config")),
        Some(&root.join("data")),
        Some(&root.join("cache")),
        Some(&root.join("state")),
    );
    let paths = ProtonPaths::new(roots.clone());
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let size = fs::metadata(&archive).unwrap().len();
    let json = format!(
        r#"[{{
          "tag_name": "GE-Proton11-17",
          "name": "GE-Proton11-17",
          "draft": false,
          "prerelease": false,
          "assets": [
            {{"name": "GE-Proton11-17-aarch64.sha512sum", "size": 160, "browser_download_url": "https://example.invalid/arm.sha512sum"}},
            {{"name": "GE-Proton11-17-aarch64.tar.gz", "size": 1, "browser_download_url": "https://example.invalid/arm.tar.gz"}},
            {{"name": "GE-Proton11-17-x86_64.sha512sum", "size": {checksum_len}, "browser_download_url": "https://example.invalid/x86.sha512sum"}},
            {{"name": "GE-Proton11-17-x86_64.tar.gz", "size": {size}, "browser_download_url": "https://example.invalid/x86.tar.gz"}}
          ]
        }}]"#,
        checksum_len = checksum.len()
    );
    let catalog =
        launcher_core::proton_manager::ReleaseCatalog::parse(&json).expect("parse release");
    let release: &ProtonRelease = catalog.latest_stable().expect("latest stable");
    assert_eq!(release.version(), "GE-Proton11-17");
    let selected = release
        .selected_asset_for(Some(TargetArch::X86_64))
        .expect("x86_64 asset");
    assert_eq!(selected.archive.name, "GE-Proton11-17-x86_64.tar.gz");

    let manager = ProtonManager::with_transport(
        paths.clone(),
        Box::new(LocalTransport {
            archive: archive.clone(),
            checksum,
        }),
    );

    let mut progress_calls = 0_usize;
    let installed = manager
        .install_release(release, &InstallOptions::default(), &mut |p| {
            progress_calls += 1;
            assert!(p.total == Some(size));
            DownloadControl::Continue
        })
        .expect("install from the real archive");
    assert_eq!(installed.version, "GE-Proton11-17");
    assert_eq!(installed.sha512, expected_hash);
    assert_eq!(installed.size, size);
    assert!(progress_calls > 0);

    let runner = manager.runner_path("GE-Proton11-17").expect("runner path");
    assert!(runner.is_file());
    assert!(manager.paths().manifest.is_file());
    let manifest = manager.load_manifest().expect("manifest");
    assert_eq!(manifest.active.as_deref(), Some("GE-Proton11-17"));
    assert_eq!(manifest.versions.len(), 1);

    // Real archive structure: symlinked shared libraries must exist and stay inside the payload.
    let payload = manager.paths().runners.join("GE-Proton11-17");
    let lib = payload.join("files/lib/i386-linux-gnu/libavcodec.so.62");
    if lib.exists() {
        assert!(
            fs::symlink_metadata(&lib)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "the real archive symlink should have been recreated"
        );
        let target = fs::read_link(&lib).unwrap();
        assert!(target.is_relative());
    }
    let version_file = fs::read_to_string(payload.join("version")).unwrap();
    assert!(version_file.contains("11-17"));

    // Discovery used by the GUI composition root.
    assert_eq!(
        active_runner_from_root(&paths.managed_root).as_deref(),
        Some(runner.as_path())
    );

    // A second install of the same verified archive is idempotent: no duplicate manifest entry.
    let again = manager
        .install_release(release, &InstallOptions::default(), &mut |_| {
            DownloadControl::Continue
        })
        .expect("idempotent reinstall");
    assert_eq!(again.version, "GE-Proton11-17");
    let manifest = manager.load_manifest().expect("manifest after reinstall");
    assert_eq!(manifest.versions.len(), 1);
    assert_eq!(manifest.active.as_deref(), Some("GE-Proton11-17"));

    // Switching is exercised against a second, minimal managed entry. It proves the real runner
    // stays untouched and the manifest policy is enforced on the real install root.
    let second = paths.runners.join("GE-Proton11-16");
    fs::create_dir_all(&second).unwrap();
    fs::write(second.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(second.join("version"), b"GE-Proton11-16\n").unwrap();
    let mut manifest = manager.load_manifest().unwrap();
    let mut entry = manifest.versions[0].clone();
    entry.version = "GE-Proton11-16".into();
    entry.folder = "GE-Proton11-16".into();
    manifest.versions.push(entry);
    manager.save_manifest(&manifest).unwrap();

    let outcome = manager
        .switch_active("GE-Proton11-16", SwitchConsent::granted())
        .expect("switch with consent");
    assert_eq!(outcome.previous.as_deref(), Some("GE-Proton11-17"));
    assert_eq!(outcome.active, "GE-Proton11-16");
    assert!(
        runner.is_file(),
        "switching must not delete the real runner"
    );

    manager
        .switch_active("GE-Proton11-17", SwitchConsent::granted())
        .expect("switch back");
    assert_eq!(
        manager.active_version().unwrap().as_deref(),
        Some("GE-Proton11-17")
    );
}
