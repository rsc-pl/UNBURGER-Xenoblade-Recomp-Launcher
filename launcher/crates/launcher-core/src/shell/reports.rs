// SPDX-License-Identifier: GPL-3.0-or-later
//! Record a diagnostic report without starting the game or any external tool.
//!
//! Upstream's "Record a report" starts `tools/report.py` and packs a ZIP after a game run. The
//! native launcher is read-only by contract, so its equivalent collects the same sections
//! through [`crate::diagnostics`] and writes them under `work/reports/`:
//!
//! * `report-<stamp>.json`: machine-readable report;
//! * `report-<stamp>.txt`: the human-readable projection shown on the diagnostics page.
//!
//! Save data is never included. A report never contains romfs/exefs dumps or executables.

use std::fs;
use std::path::{Path, PathBuf};

use crate::diagnostics::{collect_diagnostics, DiagnosticRequest, DiagnosticsLayout};
use crate::game::GameKind;
use crate::storage::StorageLayout;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedReport {
    pub json: PathBuf,
    pub text: PathBuf,
    pub reports_dir: PathBuf,
}

fn stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

/// Collect and write one report for the selected title. The caller must have chosen the install
/// root explicitly; this function only writes inside `<root>/work/reports`.
pub fn record_report(layout: &StorageLayout, game: GameKind) -> Result<RecordedReport, String> {
    let paths = DiagnosticsLayout::from_storage(layout);
    fs::create_dir_all(&paths.reports_dir)
        .map_err(|error| format!("could not create {}: {error}", paths.reports_dir.display()))?;

    let report = collect_diagnostics(&DiagnosticRequest::for_layout(layout, game));
    // A millisecond stamp is unique in practice; if it ever collides, append a counter instead
    // of overwriting a previous report.
    let mut name = format!("report-{}", stamp());
    let mut suffix = 0_u32;
    while paths.reports_dir.join(format!("{name}.json")).exists()
        || paths.reports_dir.join(format!("{name}.txt")).exists()
    {
        suffix += 1;
        name = format!("report-{}-{suffix}", stamp());
    }

    let json_path = paths.reports_dir.join(format!("{name}.json"));
    let text_path = paths.reports_dir.join(format!("{name}.txt"));
    write_new(&json_path, report.to_json().as_bytes())?;
    write_new(&text_path, report.plain_text().as_bytes())?;
    Ok(RecordedReport {
        json: json_path,
        text: text_path,
        reports_dir: paths.reports_dir,
    })
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-report-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn records_json_and_text_without_saves_or_processes() {
        let root = temp("record");
        let layout = StorageLayout::proton_package(&root, root.join("prefix"));
        let recorded = record_report(&layout, GameKind::Xc2).unwrap();
        assert!(recorded.json.is_file());
        assert!(recorded.text.is_file());
        assert!(recorded.reports_dir.ends_with("work/reports"));
        let json = fs::read_to_string(&recorded.json).unwrap();
        assert!(json.contains("\"sections\""));
        assert!(!json.contains(root.join("save").to_string_lossy().as_ref()));
        let text = fs::read_to_string(&recorded.text).unwrap();
        assert!(text.contains("XC2"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_second_report_does_not_overwrite_the_first() {
        let root = temp("record-twice");
        let layout = StorageLayout::proton_package(&root, root.join("prefix"));
        let first = record_report(&layout, GameKind::Xc2).unwrap();
        let second = record_report(&layout, GameKind::Xc2).unwrap();
        assert_ne!(first.json, second.json);
        assert!(first.json.is_file() && second.json.is_file());
        let _ = fs::remove_dir_all(root);
    }
}
