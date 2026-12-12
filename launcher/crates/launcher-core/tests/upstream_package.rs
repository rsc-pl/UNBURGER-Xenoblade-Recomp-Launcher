// SPDX-License-Identifier: GPL-3.0-or-later
//! Real-engine integration: bootstrap the pinned official package from a local archive into a
//! temporary install root, then exercise the upstream engine's pure query entry points
//! (`--emit-env`, `--check-manifest`) with no retail game data.
//!
//! Point the test at the package with `XC2_PACKAGE_ZIP` (and, optionally,
//! `XC2_PACKAGE_SUMS` for the release's `SHA256SUMS.txt`). The canonical acceptance runner
//! (`scripts/run-acceptance.sh`) supplies both and fails when the package is absent. It never
//! opens a socket and writes only under `XC2_PACKAGE_ROOT` or the system temporary directory.

#![cfg(feature = "external-upstream")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use launcher_core::setup::bootstrap::{
    bootstrap_payload, detect_existing_nup_dump, BootstrapOptions, BootstrapSource,
};
use launcher_core::setup::CancelToken;

fn engine_query(install: &Path, args: &[&str]) -> std::process::Output {
    Command::new("python3")
        .arg(install.join("app/engine/xc2_setup.py"))
        .args(args)
        .current_dir(install)
        .output()
        .expect("python3 must be available for the upstream engine query")
}

#[test]
fn real_package_bootstraps_and_the_engine_answers_pure_queries() {
    let zip = std::env::var_os("XC2_PACKAGE_ZIP")
        .map(PathBuf::from)
        .expect("set XC2_PACKAGE_ZIP to the pinned upstream package archive");
    if !zip.is_file() {
        panic!("XC2_PACKAGE_ZIP does not name a file: {}", zip.display());
    }
    let sums_path = std::env::var_os("XC2_PACKAGE_SUMS")
        .map(PathBuf::from)
        .filter(|p| p.is_file());

    let root = std::env::var_os("XC2_PACKAGE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("xc2-package-real-{}", std::process::id()))
        });
    let install = root.join("install with spaces");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&install).unwrap();

    // Existing player state: an already extracted dump and player files must survive bootstrap.
    fs::create_dir_all(install.join("nup_dump/base/exefs")).unwrap();
    fs::create_dir_all(install.join("nup_dump/base/romfs")).unwrap();
    fs::create_dir_all(install.join("nup_dump/dlc")).unwrap();
    fs::write(install.join("nup_dump/base/exefs/main"), b"NSO0").unwrap();
    fs::write(install.join("nup_dump/.nup_done"), b"dump complete").unwrap();
    fs::write(install.join("keep.txt"), b"player data").unwrap();

    let options = BootstrapOptions {
        source: BootstrapSource::Archive {
            path: zip.clone(),
            sums: sums_path,
        },
        expected_sha256: None,
        migrate: false,
    };
    let layout = bootstrap_payload(&install, &options, &CancelToken::new(), None, None)
        .expect("the pinned package must bootstrap");
    assert_eq!(layout.app_root, install.join("app"));
    assert_eq!(layout.payload_root, install.join("app"));
    assert!(layout.payload_present());
    assert!(install.join("app/engine/xc2_setup.py").is_file());
    assert!(install.join("app/runtime/xc2_rt.lib").is_file());
    assert!(install.join("app/tools/python").is_dir());
    assert_eq!(fs::read(install.join("keep.txt")).unwrap(), b"player data");
    assert_eq!(
        detect_existing_nup_dump(&install),
        Some(install.join("nup_dump"))
    );
    assert!(install.join("nup_dump/base/exefs/main").is_file());

    // Real-engine adapter: the pinned upstream base must produce the pinned working copy.
    let prepared = launcher_core::setup::native_link::prepare_adapter(
        &layout.payload_root.join("engine/xc2_setup.py"),
        &install,
    )
    .expect("the pinned base must accept the embedded adapter diff");
    // The archive may be the current pinned package or an older supported one; either way the
    // adapter must choose the revision whose pinned base hash matches the installed engine.
    let advertised = fs::read_to_string(install.join("app/PAYLOAD-VERSION"))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    if let Some(version) = advertised {
        assert_eq!(prepared.pin.upstream_version, version);
    }
    assert!(
        launcher_core::setup::SUPPORTED_ADAPTERS
            .iter()
            .any(|adapter| adapter.upstream_version == prepared.pin.upstream_version),
        "{}",
        prepared.pin.upstream_version
    );
    let patched = fs::read(&prepared.working_copy).unwrap();
    assert_eq!(
        launcher_core::updates::checksum::sha256_hex(&patched),
        prepared
            .pin
            .host_patch
            .as_ref()
            .and_then(|patch| patch.result_sha256.as_deref())
            .expect("the adapter pins the fully patched result")
    );

    // A second bootstrap must reuse the installed payload and not re-extract it.
    let marker_before = fs::read(install.join("app/.bootstrap.json")).unwrap();
    let again = bootstrap_payload(&install, &options, &CancelToken::new(), None, None).unwrap();
    assert_eq!(again, layout);
    assert_eq!(
        fs::read(install.join("app/.bootstrap.json")).unwrap(),
        marker_before
    );

    // Real engine: `--emit-env` is a pure query and proves the resolved app/ payload runs.
    let env = engine_query(&install, &["--emit-env"]);
    assert!(
        env.status.success(),
        "emit-env failed: {}",
        String::from_utf8_lossy(&env.stderr)
    );
    let env_text = String::from_utf8_lossy(&env.stdout);
    assert!(env_text.contains("XC2_301_BOOTPARAM=1"), "{env_text}");
    assert!(env_text.contains("NXRT_MEMORY_LIMIT_GB=24"), "{env_text}");

    // Real engine: `--check-manifest` reports the still-missing linked executable, not a crash.
    let manifest = engine_query(
        &install,
        &[
            "--check-manifest",
            "--repo",
            "app",
            "--install",
            ".",
            "--package",
            "--cpu",
            "x86_64+cx16+fma",
        ],
    );
    assert!(
        manifest.status.success(),
        "check-manifest failed: {}",
        String::from_utf8_lossy(&manifest.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&manifest.stdout).unwrap_or_else(|error| {
            panic!(
                "check-manifest is not JSON ({error}): {}",
                String::from_utf8_lossy(&manifest.stdout)
            )
        });
    assert_eq!(value.get("mode").and_then(|v| v.as_str()), Some("package"));
    assert_eq!(value.get("ok").and_then(|v| v.as_bool()), Some(false));
    assert!(
        value
            .get("reason")
            .and_then(|v| v.as_str())
            .is_some_and(|reason| reason.contains("xc2_boot.exe is not built yet")),
        "{value}"
    );
    assert!(
        value
            .get("stale_steps")
            .and_then(|v| v.as_array())
            .is_some_and(|steps| steps.iter().any(|step| step == "link")),
        "{value}"
    );

    let _ = fs::remove_dir_all(&root);
}
