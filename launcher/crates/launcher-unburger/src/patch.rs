// SPDX-License-Identifier: GPL-3.0-or-later
//! The bridge to upstream `tools/mods/exefs_patch.py`.
//!
//! IPS application is deliberately not reimplemented in Rust. The provider calls the same Python
//! tool the upstream launcher and setup engine call, against the same paths:
//!
//! ```text
//! python exefs_patch.py --exefs <install>/exefs --mods <install>/mods
//!                       --out <install>/build/exefs-patched --ini <install>/nxrt.ini
//! ```
//!
//! The output is the staging copy the lift step consumes. The vanilla `exefs/` is only read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use launcher_core::platform::process::quiet_command;
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct AppliedPatch {
    #[serde(default)]
    pub module: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub records: usize,
    #[serde(default)]
    pub build_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct UnmatchedPatch {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub build_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct PatchState {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub modules: BTreeMap<String, String>,
    #[serde(default)]
    pub applied: Vec<AppliedPatch>,
    #[serde(default)]
    pub unmatched: Vec<UnmatchedPatch>,
}

impl PatchState {
    pub fn changed_modules(&self, previous: &PatchState) -> Vec<String> {
        let mut changed: Vec<String> = self
            .modules
            .iter()
            .filter(|(m, h)| previous.modules.get(*m) != Some(*h))
            .map(|(m, _)| m.clone())
            .collect();
        // A module that was patched before and is now clean must be re-lifted too.
        for m in previous.modules.keys() {
            if !self.modules.contains_key(m) && !changed.contains(m) {
                changed.push(m.clone());
            }
        }
        changed.sort();
        changed
    }

    pub fn patched_modules(&self) -> Vec<String> {
        self.modules
            .iter()
            .filter(|(_, h)| !h.is_empty())
            .map(|(m, _)| m.clone())
            .collect()
    }
}

pub trait CommandRunner {
    fn run(&self, command: &PatchCommand) -> Result<String, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, command: &PatchCommand) -> Result<String, String> {
        let mut child = Command::new(&command.program);
        child.args(&command.args).current_dir(&command.cwd);
        let output = quiet_command(&mut child)
            .output()
            .map_err(|e| format!("could not start {}: {e}", command.program.display()))?;
        if !output.status.success() {
            return Err(format!(
                "{} failed: {}{}",
                command.program.display(),
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

pub fn script_path(payload_root: &Path) -> PathBuf {
    payload_root
        .join("tools")
        .join("mods")
        .join("exefs_patch.py")
}

/// Build the exact upstream invocation. `dry_run` is used for validation/planning; the real run
/// is the only step that writes `build/exefs-patched`.
pub fn invocation(
    python: &Path,
    payload_root: &Path,
    install_root: &Path,
    dry_run: bool,
) -> PatchCommand {
    invocation_with_exefs(
        python,
        payload_root,
        install_root,
        &install_root.join("exefs"),
        dry_run,
    )
}

/// Like [`invocation`], but with an explicit vanilla ExeFS source. The XB3 `.nup` import writes
/// the Switch 2 ExeFS under `<install>/nup_dump/exefs`, so the XB3 provider resolves that folder
/// instead of assuming a root `exefs` junction. The output stays `<install>/build/exefs-patched`.
pub fn invocation_with_exefs(
    python: &Path,
    payload_root: &Path,
    install_root: &Path,
    exefs: &Path,
    dry_run: bool,
) -> PatchCommand {
    let script = script_path(payload_root);
    let mut args = vec![
        script.to_string_lossy().into_owned(),
        "--exefs".into(),
        exefs.to_string_lossy().into_owned(),
        "--mods".into(),
        install_root.join("mods").to_string_lossy().into_owned(),
        "--out".into(),
        install_root
            .join("build")
            .join("exefs-patched")
            .to_string_lossy()
            .into_owned(),
        "--ini".into(),
        install_root.join("nxrt.ini").to_string_lossy().into_owned(),
    ];
    if dry_run {
        args.push("--dry-run".into());
    }
    PatchCommand {
        program: python.to_path_buf(),
        args,
        cwd: payload_root.to_path_buf(),
    }
}

pub fn parse_state(stdout: &str) -> Result<PatchState, String> {
    // The upstream tool prints one JSON object. Tolerate a preceding log line by finding the first
    // `{`; the tool itself does not mix logs into stdout, but a wrapper may.
    let start = stdout
        .find('{')
        .ok_or_else(|| "exefs_patch.py printed no JSON state".to_string())?;
    let end = stdout
        .rfind('}')
        .ok_or_else(|| "exefs_patch.py printed incomplete JSON".to_string())?;
    serde_json::from_str(&stdout[start..=end])
        .map_err(|e| format!("exefs_patch.py returned invalid JSON: {e}"))
}

pub fn apply(runner: &dyn CommandRunner, command: &PatchCommand) -> Result<PatchState, String> {
    let stdout = runner.run(command)?;
    parse_state(&stdout)
}

/// SHA-256 of the sorted patched ExeFS tree, excluding the state file and directories. Used as
/// evidence in the manifest; the live state remains `build/exefs-patched/m3_state.json`.
pub fn tree_sha256(root: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::fs;
    let mut files: Vec<PathBuf> = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for e in fs::read_dir(dir)?.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.is_file() && p.file_name().and_then(|n| n.to_str()) != Some("m3_state.json")
            {
                out.push(p);
            }
        }
        Ok(())
    }
    if root.is_dir() {
        walk(root, &mut files).map_err(|e| e.to_string())?;
    }
    files.sort();
    let mut h = Sha256::new();
    for p in files {
        let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy();
        h.update(rel.as_bytes());
        h.update([0u8]);
        h.update(fs::read(&p).map_err(|e| e.to_string())?);
        h.update([0u8]);
    }
    Ok(format!("{:x}", h.finalize()))
}

pub fn read_state_file(install_root: &Path) -> Option<PatchState> {
    use std::fs;
    let p = install_root
        .join("build")
        .join("exefs-patched")
        .join("m3_state.json");
    serde_json::from_str(&fs::read_to_string(p).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRunner(String);

    impl CommandRunner for FakeRunner {
        fn run(&self, _command: &PatchCommand) -> Result<String, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn command_reuses_the_upstream_script_and_staging_copy() {
        let c = invocation(
            Path::new("/usr/bin/python3"),
            Path::new("/g/app"),
            Path::new("/g"),
            true,
        );
        assert_eq!(c.program, PathBuf::from("/usr/bin/python3"));
        assert_eq!(c.args[0], "/g/app/tools/mods/exefs_patch.py");
        assert!(c
            .args
            .windows(2)
            .any(|w| w[0] == "--exefs" && w[1] == "/g/exefs"));
        assert!(c
            .args
            .windows(2)
            .any(|w| w[0] == "--mods" && w[1] == "/g/mods"));
        assert!(c
            .args
            .windows(2)
            .any(|w| w[0] == "--out" && w[1] == "/g/build/exefs-patched"));
        assert!(c
            .args
            .windows(2)
            .any(|w| w[0] == "--ini" && w[1] == "/g/nxrt.ini"));
        assert!(c.args.iter().any(|a| a == "--dry-run"));
    }

    #[test]
    fn parses_state_and_computes_changed_modules() {
        let before = PatchState {
            active: true,
            modules: [("main".into(), "a".into()), ("sdk".into(), "b".into())]
                .into_iter()
                .collect(),
            applied: vec![],
            unmatched: vec![],
        };
        let after = PatchState {
            active: true,
            modules: [("main".into(), "c".into()), ("sdk".into(), "b".into())]
                .into_iter()
                .collect(),
            applied: vec![AppliedPatch {
                module: "main".into(),
                source: "UNBURGER:8BEF.ips".into(),
                records: 3,
                build_id: "8bef".into(),
            }],
            unmatched: vec![],
        };
        assert_eq!(after.changed_modules(&before), vec!["main"]);
        assert_eq!(after.patched_modules(), vec!["main", "sdk"]);
    }

    #[test]
    fn real_apply_path_parses_stdout() {
        let stdout = r#"{"active":true,"modules":{"main":"abc"},"applied":[{"module":"main","source":"x","records":1,"build_id":"y"}],"unmatched":[]}"#;
        let state = apply(
            &FakeRunner(stdout.into()),
            &invocation(
                Path::new("python3"),
                Path::new("/p"),
                Path::new("/g"),
                false,
            ),
        )
        .unwrap();
        assert!(state.active);
        assert_eq!(state.modules.get("main").unwrap(), "abc");
    }
}
