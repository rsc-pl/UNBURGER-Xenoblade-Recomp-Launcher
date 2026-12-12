// SPDX-License-Identifier: GPL-3.0-or-later
//! Real shader-harness release-bundle installation.
//!
//! These tests need an actual bundle and are compiled only with the `external-harness` feature.
//! The canonical acceptance runner (`scripts/run-acceptance.sh`) enables the feature, supplies
//! `XC2_HARNESS_ARCHIVE` and fails when it is absent. The bundle is produced by
//! `shader-harness/build.sh` from the current public source, so every run tests the translator
//! the release would ship. Running the hermetic `cargo test` suite without the feature compiles
//! this target with zero cases; it must never be reported as a passing external acceptance run.

#![cfg(feature = "external-harness")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use launcher_core::toolchain::{
    ensure_harness, find_harness_archive, sibling_archive_sha256, ToolchainError, ToolchainLayout,
    HARNESS_ARCHIVE_NAME, HARNESS_EXECUTABLE, HARNESS_MANIFEST_FILE, HARNESS_VERSION,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-harness-archive-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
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

fn archive_from_env() -> PathBuf {
    let path = std::env::var_os("XC2_HARNESS_ARCHIVE")
        .expect("XC2_HARNESS_ARCHIVE must point at the bundle built by shader-harness/build.sh");
    let path = PathBuf::from(path);
    assert!(
        path.is_file(),
        "XC2_HARNESS_ARCHIVE does not name a file: {}",
        path.display()
    );
    path
}

fn warp_test_count(root: &Path, harness: &Path) -> usize {
    let out = root.join("warp");
    let status = Command::new(harness)
        .arg("--warp-tests")
        .arg(&out)
        .status()
        .unwrap_or_else(|error| panic!("could not run {}: {error}", harness.display()));
    assert!(
        status.success(),
        "{} failed with {status}; the installed translator could not resolve its managed dependencies",
        harness.display()
    );
    fs::read_dir(&out)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "spv"))
        .count()
}

fn no_extract_leftovers(layout: &ToolchainLayout) {
    let leftovers: Vec<_> = fs::read_dir(&layout.root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".harness-extract-"))
                .collect()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "extraction leaked {leftovers:?}");
}

#[test]
fn the_current_source_bundle_installs_from_its_manifest_and_runs() {
    let archive = archive_from_env();
    let root = TempDir::new("current");
    let layout = ToolchainLayout::new(&root.0);
    let installed = layout
        .install_harness_from_archive(&archive, sibling_archive_sha256(&archive).as_deref())
        .expect("the bundle built by shader-harness/build.sh must match its own manifest");
    assert!(installed.is_file());
    assert_eq!(installed.file_name().unwrap(), HARNESS_EXECUTABLE);
    let manifest = installed.with_file_name(HARNESS_MANIFEST_FILE);
    assert!(
        manifest.is_file(),
        "the installed bundle keeps its manifest"
    );
    assert!(installed
        .with_file_name("Ryujinx.Graphics.Shader.dll")
        .is_file());
    // A verified installed harness is reused without extracting the bundle again.
    assert_eq!(ensure_harness(&layout).unwrap(), installed);
    // The current translator's synthetic Ampere corpus, including the `SURED.D` decoder entry.
    assert_eq!(warp_test_count(&root.0, &installed), 57);
}

#[test]
fn a_bundle_whose_payload_no_longer_matches_its_manifest_is_refused() {
    let archive = archive_from_env();
    let root = TempDir::new("tamper");
    let layout = ToolchainLayout::new(&root.0);
    let staging = root.0.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let status = Command::new("tar")
        .arg("-xJf")
        .arg(&archive)
        .arg("-C")
        .arg(&staging)
        .status()
        .unwrap();
    assert!(status.success(), "could not unpack the source bundle");
    let dist = staging.join("dist");
    assert!(dist.is_dir(), "the bundle has no dist/ directory");
    let payload = dist.join("Ryujinx.Graphics.Shader.dll");
    let mut bytes = fs::read(&payload).unwrap();
    bytes.push(0);
    fs::write(&payload, bytes).unwrap();
    let tampered = root.0.join(HARNESS_ARCHIVE_NAME);
    let status = Command::new("tar")
        .arg("-cJf")
        .arg(&tampered)
        .arg("-C")
        .arg(&staging)
        .arg("dist")
        .status()
        .unwrap();
    assert!(status.success(), "could not repack the altered bundle");

    let error = layout
        .install_harness_from_archive(&tampered, None)
        .expect_err("an altered payload must not install");
    assert!(
        matches!(error, ToolchainError::Checksum { .. }),
        "expected a checksum failure, got {error:?}"
    );
    assert!(!layout.harness_dir(HARNESS_VERSION).exists());
    no_extract_leftovers(&layout);
}

#[test]
fn a_bundle_without_a_user_override_is_not_invented_from_the_network() {
    // The packaged launcher finds its bundle under `tools/shader-harness` or beside the
    // executable; with no bundle and no installed harness the lookup reports exactly that.
    let root = TempDir::new("absent");
    let layout = ToolchainLayout::new(&root.0);
    assert_eq!(find_harness_archive(&layout), None);
    let error = ensure_harness(&layout).expect_err("no bundle and no install is an error");
    assert!(matches!(error, ToolchainError::Artifact(_)));
    assert!(error.to_string().contains(HARNESS_ARCHIVE_NAME));
}
