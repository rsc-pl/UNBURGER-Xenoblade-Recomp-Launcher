// SPDX-License-Identifier: GPL-3.0-or-later
//! Enforce the GUI boundary mechanically. This test reads source files only; it never spawns a
//! process and never writes to an install.
//!
//! The GUI is a view + composition root. It must not construct processes (that belongs to
//! `launcher-core::app_service`) and it must not depend on or name a direct HTTP client: network
//! I/O is owned by `launcher-core` workers using the transport adapter it re-exports.

use std::fs;
use std::path::Path;

/// Tokens that would mean the GUI is (re)implementing a forbidden capability. `ureq` is checked
/// case-sensitively so the re-exported `UreqTransport` adapter type is not a false positive; a
/// direct `ureq::` use or `use ureq` import still fails.
const FORBIDDEN_SOURCE: &[&str] = &[
    "std::process",
    "Command::new",
    "reqwest",
    "ureq::",
    "use ureq",
    "extern crate ureq",
];

fn visit(dir: &Path, offenders: &mut Vec<String>) {
    for entry in fs::read_dir(dir).expect("source directory must be readable") {
        let entry = entry.expect("entry must be readable");
        let path = entry.path();
        if path.is_dir() {
            visit(&path, offenders);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let text = fs::read_to_string(&path).expect("source file must be readable");
            for token in FORBIDDEN_SOURCE {
                if text.contains(token) {
                    offenders.push(format!("{} contains {token}", path.display()));
                }
            }
        }
    }
}

#[test]
fn gui_source_has_no_process_construction_or_direct_http_client() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    visit(&source, &mut offenders);
    assert!(
        offenders.is_empty(),
        "GUI source must not construct processes or HTTP clients: {offenders:?}"
    );
}

#[test]
fn the_gui_manifest_has_no_process_or_http_client_dependency() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let text = fs::read_to_string(&manifest).expect("manifest must be readable");
    let lower = text.to_ascii_lowercase();
    for forbidden in ["reqwest", "ureq", "tauri"] {
        assert!(
            !lower.contains(forbidden),
            "{} must not depend on {forbidden}",
            manifest.display()
        );
    }
}

#[test]
fn the_updater_is_not_the_tauri_updater() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for manifest in [
        crate_root.join("Cargo.toml"),
        crate_root.join("../launcher-core/Cargo.toml"),
    ] {
        let text = fs::read_to_string(&manifest).expect("manifest must be readable");
        assert!(
            !text.to_ascii_lowercase().contains("tauri"),
            "{} must not depend on a Tauri runtime or updater",
            manifest.display()
        );
    }
}
