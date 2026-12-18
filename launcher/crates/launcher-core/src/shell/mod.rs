// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Linux equivalents of the upstream launcher's "open" and report actions.
//!
//! The GUI may not construct a process (`launcher-gui/tests/no_process.rs`), so every
//! `xdg-open` invocation lives here, behind the [`Opener`] trait. The production implementation
//! is fire-and-forget: it spawns the desktop opener, drops the `Child` and never waits. Tests use
//! a fake opener and assert the exact path without starting anything.
//!
//! This module also owns:
//!
//! * save import (folder or ZIP, traversal-rejecting, with a backup of replaced files);
//! * the Steam shortcut *plan* (binary KeyValues byte-for-byte compatible with the upstream
//!   `steam.rs`), written where the player chooses rather than into Steam's `userdata/`;
//! * report recording (`work/reports/report-<stamp>.json` / `.txt`).
//!
//! Nothing here mutates `mods/`, `game/`, `voice_subtitles/` or `nxrt.ini`.

use std::path::{Path, PathBuf};

pub mod reports;
pub mod saves;
pub mod steam;

pub use reports::{record_report, RecordedReport};
pub use saves::{import_saves, SaveImport};
pub use steam::{
    build_shortcut_vdf, discover_accounts, parse_shortcuts_vdf, remove_shortcut_from_account,
    rollback_shortcut, shortcut_id, steam_is_running, write_shortcut_plan,
    write_shortcut_to_account, SteamAccount, SteamConsent, SteamPlan, SteamShortcut,
    SteamWriteOutcome,
};

/// The files upstream lists on the Play page (`play.rs:REPORT_FILES`).
pub const REPORT_FILES: [&str; 4] = [
    "fefw_crash.txt",
    "fefw_freeze.txt",
    "fefw_fatal.txt",
    "fefw.log",
];

/// One "open with the desktop" operation. Kept as a trait so tests never spawn a process.
pub trait Opener: Send + Sync {
    /// Open a file or directory. Implementations must not block on the child.
    fn open(&self, path: &Path) -> Result<(), String>;
}

/// Production opener: `xdg-open <path>`, detached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOpener {
    pub program: PathBuf,
}

impl Default for CommandOpener {
    fn default() -> Self {
        Self {
            program: PathBuf::from("xdg-open"),
        }
    }
}

impl CommandOpener {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }
}

impl Opener for CommandOpener {
    fn open(&self, path: &Path) -> Result<(), String> {
        use std::process::{Command, Stdio};
        let mut command = Command::new(&self.program);
        command
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = crate::platform::process::quiet_command(&mut command)
            .spawn()
            .map_err(|error| {
                format!(
                    "could not open {} with {}: {error}",
                    path.display(),
                    self.program.display()
                )
            })?;
        // Fire and forget. `Child::drop` does not wait; reaping is not needed for a one-shot
        // desktop opener and waiting would freeze the GUI thread.
        let _ = child.id();
        Ok(())
    }
}

/// Validate then open an absolute HTTPS URL with the desktop opener. Release metadata supplies the
/// release page; a relative, insecure or whitespace-bearing value is refused so a stale view cannot
/// invoke a non-web handler.
pub fn open_url(opener: &dyn Opener, url: &str) -> Result<String, String> {
    if url
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!("{url:?} is not a usable HTTPS address"));
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(format!("{url:?} is not an HTTPS address"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.starts_with('.') {
        return Err(format!("{url:?} is not a usable HTTPS address"));
    }
    opener.open(Path::new(url))?;
    Ok(url.to_string())
}

/// Validate then open a directory, optionally creating it first (upstream creates `mods/`,
/// `voice_subtitles/` and `work/reports/` before opening them).
pub fn open_directory(opener: &dyn Opener, path: &Path, create: bool) -> Result<PathBuf, String> {
    if create {
        std::fs::create_dir_all(path)
            .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    }
    if !path.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }
    opener.open(path)?;
    Ok(path.to_path_buf())
}

/// Open one allow-listed log/report file. Upstream only exposes `REPORT_FILES`; a path outside
/// the run folder or with another name is refused, so a stale model cannot open arbitrary files.
pub fn open_report_file(
    opener: &dyn Opener,
    run_dir: &Path,
    name: &str,
) -> Result<PathBuf, String> {
    if !REPORT_FILES.contains(&name) {
        return Err(format!(
            "{name:?} cannot be opened from here; choose one of {}",
            REPORT_FILES.join(", ")
        ));
    }
    let path = run_dir.join(name);
    if !path.is_file() {
        return Err(format!("{name} does not exist in {}", run_dir.display()));
    }
    opener.open(&path)?;
    Ok(path)
}

/// The newest allow-listed report/log file in the run folder, if any. Used by `play.open_log`.
pub fn newest_report_file(run_dir: &Path) -> Option<PathBuf> {
    REPORT_FILES
        .iter()
        .map(|name| run_dir.join(name))
        .filter(|path| path.is_file())
        .max_by_key(|path| {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
        })
}

/// Open `<install>/voice_subtitles`, creating it like upstream.
pub fn open_voice_dir(
    opener: &dyn Opener,
    layout: &crate::storage::StorageLayout,
) -> Result<PathBuf, String> {
    open_directory(opener, &layout.shared.voice_subtitles, true)
}

/// Open one `mods/<name>` folder. The name is validated by the existing mod importer rules.
pub fn open_mod_folder(
    opener: &dyn Opener,
    layout: &crate::storage::StorageLayout,
    name: &str,
) -> Result<PathBuf, String> {
    let name = crate::mods::importer::validate_mod_name(name)
        .map_err(|error| format!("not a mod folder: {error}"))?;
    let path = layout.shared.mods.join(name);
    open_directory(opener, &path, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeOpener {
        opened: Mutex<Vec<PathBuf>>,
    }

    impl Opener for FakeOpener {
        fn open(&self, path: &Path) -> Result<(), String> {
            self.opened.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
    }

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-shell-{name}-{}-{}",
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
    fn open_directory_creates_only_when_asked_and_uses_the_opener() {
        let root = temp("open-dir");
        let opener = FakeOpener::default();
        let mods = root.join("mods");
        assert!(open_directory(&opener, &mods, false).is_err());
        assert_eq!(open_directory(&opener, &mods, true).unwrap(), mods);
        assert_eq!(
            opener.opened.lock().unwrap().as_slice(),
            std::slice::from_ref(&mods)
        );
        assert!(mods.is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn open_url_accepts_https_and_refuses_other_targets() {
        let opener = FakeOpener::default();
        let url = "https://github.com/rsc-pl/Xenoblade-2-Unburger/releases/tag/v0.9.5";
        assert_eq!(open_url(&opener, url).unwrap(), url);
        assert_eq!(
            opener.opened.lock().unwrap().as_slice(),
            &[PathBuf::from(url)]
        );

        for rejected in [
            "http://example.invalid",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "relative/path",
            "https://",
            "https:///releases",
            "https://example.invalid/a b",
            "https://example.invalid/a\nb",
        ] {
            assert!(open_url(&opener, rejected).is_err(), "{rejected:?}");
        }
        assert_eq!(opener.opened.lock().unwrap().len(), 1);
    }

    #[test]
    fn open_report_file_refuses_names_outside_the_allowlist() {
        let root = temp("open-report");
        let opener = FakeOpener::default();
        std::fs::write(root.join("fefw.log"), b"log").unwrap();
        assert_eq!(
            open_report_file(&opener, &root, "fefw.log").unwrap(),
            root.join("fefw.log")
        );
        assert!(open_report_file(&opener, &root, "../../etc/passwd").is_err());
        assert_eq!(
            opener.opened.lock().unwrap().as_slice(),
            &[root.join("fefw.log")]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn newest_report_file_picks_the_allowlisted_file() {
        let root = temp("newest-report");
        std::fs::write(root.join("fefw.log"), b"1").unwrap();
        std::fs::write(root.join("notes.txt"), b"x").unwrap();
        let newest = newest_report_file(&root).unwrap();
        assert_eq!(newest.file_name().unwrap(), "fefw.log");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mod_folder_names_are_validated_before_opening() {
        let root = temp("mod-folder");
        let layout = crate::storage::StorageLayout::proton_package(&root, root.join("prefix"));
        std::fs::create_dir_all(layout.shared.mods.join("Cool Mod")).unwrap();
        let opener = FakeOpener::default();
        assert_eq!(
            open_mod_folder(&opener, &layout, "Cool Mod").unwrap(),
            layout.shared.mods.join("Cool Mod")
        );
        assert!(open_mod_folder(&opener, &layout, "../escape").is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
