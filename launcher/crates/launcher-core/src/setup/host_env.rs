// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic host discovery for the native runtime build.
//!
//! The Setup doctor, the CMake configure and the native boot scripts must agree on the tools,
//! pkg-config executable and media package search paths they use. A desktop launch often has a
//! shorter PATH and no shell-provided pkg-config path, while the same libraries are installed
//! under a supported Homebrew prefix. Discovery keeps explicit user overrides in front, preserves
//! a working system installation, and only adds a validated Homebrew prefix when it is needed or
//! supplies the resolved packages.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::platform::process::quiet_command;

/// The media decoder packages the shared runtime requires.
pub const MEDIA_PACKAGES: [&str; 5] = ["opus", "vpx", "vorbis", "ogg", "dav1d"];

const HOMEBREW_FORMULAS: [(&str, &str); 5] = [
    ("opus", "opus"),
    ("vpx", "libvpx"),
    ("vorbis", "libvorbis"),
    ("ogg", "libogg"),
    ("dav1d", "dav1d"),
];

/// The environment values discovery reads. Tests construct one without mutating the process
/// environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostEnvSnapshot {
    pub home: Option<PathBuf>,
    pub path: Vec<PathBuf>,
    pub homebrew_prefix: Option<PathBuf>,
    pub pkg_config: Option<OsString>,
    pub pkg_config_path: Vec<PathBuf>,
    pub pkg_config_libdir: Option<OsString>,
    pub ld_library_path: Vec<PathBuf>,
    pub cc: Option<OsString>,
    pub cxx: Option<OsString>,
}

impl HostEnvSnapshot {
    pub fn from_process() -> Self {
        let split = |name: &str| -> Vec<PathBuf> {
            std::env::var_os(name)
                .map(|value| {
                    std::env::split_paths(&value)
                        .filter(|path| !path.as_os_str().is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        let nonempty = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        Self {
            home: nonempty("HOME").map(PathBuf::from),
            path: split("PATH"),
            homebrew_prefix: nonempty("HOMEBREW_PREFIX").map(PathBuf::from),
            pkg_config: nonempty("PKG_CONFIG"),
            pkg_config_path: split("PKG_CONFIG_PATH"),
            pkg_config_libdir: nonempty("PKG_CONFIG_LIBDIR"),
            ld_library_path: split("LD_LIBRARY_PATH"),
            cc: nonempty("CC"),
            cxx: nonempty("CXX"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedPrefix {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomebrewPrefix {
    pub root: PathBuf,
    pub pkg_config_dirs: Vec<PathBuf>,
    pub explicit: bool,
}

/// The effective discovery result shared by the doctor, child build commands and runtime plans.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostEnvironment {
    pub snapshot: HostEnvSnapshot,
    pub homebrew: Option<HomebrewPrefix>,
    pub rejected_prefixes: Vec<RejectedPrefix>,
    pub path_dirs: Vec<PathBuf>,
    pub resolved_cc: Option<PathBuf>,
    pub resolved_cxx: Option<PathBuf>,
    pub pkg_config: Option<PathBuf>,
    pub pkg_config_error: Option<String>,
    pub tool_errors: Vec<String>,
    pub pkg_config_path: Vec<PathBuf>,
    pub missing_packages: Vec<String>,
    pub library_dirs: Vec<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub uses_homebrew: bool,
}

impl HostEnvironment {
    pub fn detect() -> Self {
        Self::detect_with(&HostEnvSnapshot::from_process())
    }

    pub fn detect_with(snapshot: &HostEnvSnapshot) -> Self {
        let (homebrew, rejected_prefixes) = detect_homebrew(snapshot);
        detect_parts(snapshot, homebrew, rejected_prefixes)
    }

    /// Environment pairs a build command needs when discovery changes an inherited value.
    /// With no supported Homebrew prefix this is empty, so the build script keeps the inherited
    /// environment unchanged.
    pub fn build_env_pairs() -> Vec<(String, String)> {
        let snapshot = HostEnvSnapshot::from_process();
        let (homebrew, rejected_prefixes) = detect_homebrew(&snapshot);
        if homebrew.is_none() {
            return Vec::new();
        }
        detect_parts(&snapshot, homebrew, rejected_prefixes).env_overrides()
    }

    /// The runtime loader path pair for a build that resolved libraries from Homebrew. The
    /// inherited `LD_LIBRARY_PATH` entries stay first; other installations add nothing.
    pub fn runtime_env_pairs() -> Vec<(String, String)> {
        let snapshot = HostEnvSnapshot::from_process();
        let (homebrew, rejected_prefixes) = detect_homebrew(&snapshot);
        if homebrew.is_none() {
            return Vec::new();
        }
        detect_parts(&snapshot, homebrew, rejected_prefixes)
            .runtime_library_env()
            .into_iter()
            .collect()
    }

    /// Add the discovered Homebrew library directories to the runtime environment map before
    /// explicit launch overrides are applied. An existing `LD_LIBRARY_PATH` entry in the map is
    /// extended rather than replaced.
    pub fn apply_runtime_env(env: &mut std::collections::BTreeMap<String, String>) {
        let Some((_, value)) = Self::runtime_env_pairs().into_iter().next() else {
            return;
        };
        let inherited = env
            .get("LD_LIBRARY_PATH")
            .cloned()
            .or_else(|| std::env::var("LD_LIBRARY_PATH").ok())
            .unwrap_or_default();
        let mut combined: Vec<OsString> = std::env::split_paths(&inherited)
            .map(|path| path.into_os_string())
            .collect();
        for entry in std::env::split_paths(&OsString::from(value)) {
            let value = entry.into_os_string();
            if !combined.iter().any(|existing| existing == &value) {
                combined.push(value);
            }
        }
        if let Ok(joined) = std::env::join_paths(combined) {
            env.insert(
                "LD_LIBRARY_PATH".into(),
                joined.to_string_lossy().into_owned(),
            );
        }
    }

    pub fn env_overrides(&self) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        if self.path_dirs != self.snapshot.path {
            if let Ok(joined) = std::env::join_paths(&self.path_dirs) {
                pairs.push(("PATH".to_string(), joined.to_string_lossy().into_owned()));
            }
        }
        if !self.pkg_config_path.is_empty() {
            if let Ok(joined) = std::env::join_paths(&self.pkg_config_path) {
                pairs.push((
                    "PKG_CONFIG_PATH".to_string(),
                    joined.to_string_lossy().into_owned(),
                ));
            }
        }
        pairs
    }

    pub fn runtime_library_env(&self) -> Option<(String, String)> {
        if self.library_dirs.is_empty() {
            return None;
        }
        let mut dirs = self.snapshot.ld_library_path.clone();
        for dir in &self.library_dirs {
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        let joined = std::env::join_paths(&dirs).ok()?;
        Some((
            "LD_LIBRARY_PATH".to_string(),
            joined.to_string_lossy().into_owned(),
        ))
    }

    pub fn pkg_config_search_display(&self) -> String {
        if self.pkg_config_path.is_empty() {
            "pkg-config default paths".to_string()
        } else {
            self.pkg_config_path
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(":")
        }
    }

    pub fn media_ldflags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        for dir in &self.library_dirs {
            let dir = dir.display().to_string();
            flags.push(format!("-L{dir}"));
            flags.push(format!("-Wl,-rpath,{dir}"));
        }
        flags
    }

    pub fn media_includes(&self) -> Vec<String> {
        self.include_dirs
            .iter()
            .map(|dir| format!("-idirafter {}", dir.display()))
            .collect()
    }

    /// Resolve a tool name or explicit override against the effective PATH.
    pub fn resolve_tool(&self, name: &str) -> Option<PathBuf> {
        find_in_dirs(name, &self.path_dirs)
    }

    pub fn missing_tool_label(&self, value: Option<&OsStr>, default_name: &str) -> String {
        match value {
            Some(explicit) if !explicit.is_empty() => explicit.to_string_lossy().into_owned(),
            _ => default_name.to_string(),
        }
    }
}

fn executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|candidate| executable_file(candidate))
}

fn resolve_tool_value(
    explicit: Option<&OsString>,
    label: &str,
    default_name: &str,
    dirs: &[PathBuf],
) -> (Option<PathBuf>, Option<String>) {
    if let Some(value) = explicit.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        let has_separator = value.to_string_lossy().contains('/');
        let resolved = if has_separator {
            executable_file(&path).then_some(path)
        } else {
            find_in_dirs(&value.to_string_lossy(), dirs)
        };
        return match resolved {
            Some(path) => (Some(path), None),
            None => (
                None,
                Some(format!(
                    "{}={} is not an executable on PATH",
                    label,
                    value.to_string_lossy()
                )),
            ),
        };
    }
    (find_in_dirs(default_name, dirs), None)
}

fn dedupe_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

fn homebrew_candidates(snapshot: &HostEnvSnapshot) -> Vec<(PathBuf, bool)> {
    if let Some(explicit) = &snapshot.homebrew_prefix {
        return vec![(explicit.clone(), true)];
    }
    let root = Path::new("/");
    let mut roots = vec![
        (
            root.join("home").join("linuxbrew").join(".linuxbrew"),
            false,
        ),
        (
            root.join("var")
                .join("home")
                .join("linuxbrew")
                .join(".linuxbrew"),
            false,
        ),
    ];
    if let Some(home) = &snapshot.home {
        roots.push((home.join(".linuxbrew"), false));
    }
    let mut seen = BTreeSet::new();
    roots
        .into_iter()
        .filter(|(root, _)| seen.insert(root.clone()))
        .collect()
}

fn prefix_pkg_config_dirs(root: &Path) -> Vec<PathBuf> {
    let mut relative = vec![
        "lib/pkgconfig".to_string(),
        "lib64/pkgconfig".to_string(),
        "share/pkgconfig".to_string(),
    ];
    for (_, formula) in HOMEBREW_FORMULAS {
        relative.push(format!("opt/{formula}/lib/pkgconfig"));
    }
    dedupe_paths(
        relative
            .into_iter()
            .map(|rel| root.join(rel))
            .filter(|path| path.is_dir()),
    )
}

fn prefix_reference_files(root: &Path) -> Vec<PathBuf> {
    let mut relative = vec![
        "bin/pkg-config".to_string(),
        "bin/pkgconf".to_string(),
        "bin/cmake".to_string(),
        "bin/ninja".to_string(),
        "bin/clang++".to_string(),
    ];
    for (_, formula) in HOMEBREW_FORMULAS {
        let name = formula.trim_start_matches("lib");
        relative.push(format!("lib/lib{name}.so"));
        relative.push(format!("opt/{formula}/lib/lib{name}.so"));
    }
    relative.into_iter().map(|rel| root.join(rel)).collect()
}

fn host_elf_machine() -> Option<u16> {
    match std::env::consts::ARCH {
        "x86_64" => Some(62),
        "aarch64" => Some(183),
        _ => None,
    }
}

fn machine_name(machine: u16) -> &'static str {
    match machine {
        62 => "x86_64",
        183 => "aarch64",
        _ => "unknown",
    }
}

/// Validate the ELF class, byte order and machine of a host executable or shared library.
pub fn host_elf_problem(path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| format!("cannot read: {error}"))?;
    let mut header = [0u8; 20];
    file.read_exact(&mut header)
        .map_err(|_| "truncated ELF header".to_string())?;
    if &header[..4] != b"\x7fELF" {
        return Err("missing ELF magic".into());
    }
    if header[4] != 2 {
        return Err("32-bit ELF, expected 64-bit".into());
    }
    if header[5] != 1 {
        return Err("big-endian ELF, expected little-endian".into());
    }
    let expected = host_elf_machine().ok_or_else(|| "unsupported host architecture".to_string())?;
    let found = u16::from_le_bytes([header[18], header[19]]);
    if found != expected {
        return Err(format!(
            "ELF machine {found} ({}), expected {expected} ({})",
            machine_name(found),
            machine_name(expected)
        ));
    }
    Ok(())
}

fn is_elf_file(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

fn validate_homebrew_root(root: &Path, explicit: bool) -> Result<HomebrewPrefix, String> {
    if !root.is_dir() {
        return Err("does not exist or is not a directory".into());
    }
    let pkg_config_dirs = prefix_pkg_config_dirs(root);
    if pkg_config_dirs.is_empty() {
        return Err(
            "no pkg-config directory found (looked for lib/pkgconfig, share/pkgconfig and opt/<formula>/lib/pkgconfig)"
                .into(),
        );
    }
    let mut found_elf = false;
    for reference in prefix_reference_files(root) {
        if !reference.is_file() {
            continue;
        }
        if !is_elf_file(&reference) {
            continue;
        }
        found_elf = true;
        if let Err(reason) = host_elf_problem(&reference) {
            return Err(format!(
                "{} is not a usable host ELF: {reason}",
                reference.display()
            ));
        }
        break;
    }
    if !found_elf {
        return Err(
            "no ELF executable or shared library found to validate the prefix architecture".into(),
        );
    }
    Ok(HomebrewPrefix {
        root: root.to_path_buf(),
        pkg_config_dirs,
        explicit,
    })
}

fn detect_homebrew(snapshot: &HostEnvSnapshot) -> (Option<HomebrewPrefix>, Vec<RejectedPrefix>) {
    let mut rejected = Vec::new();
    for (root, explicit) in homebrew_candidates(snapshot) {
        if !root.is_dir() {
            if explicit {
                rejected.push(RejectedPrefix {
                    path: root,
                    reason: "does not exist or is not a directory".into(),
                });
            }
            continue;
        }
        match validate_homebrew_root(&root, explicit) {
            Ok(prefix) => return (Some(prefix), rejected),
            Err(reason) => rejected.push(RejectedPrefix { path: root, reason }),
        }
        if explicit {
            break;
        }
    }
    (None, rejected)
}

fn effective_path_dirs(
    snapshot: &HostEnvSnapshot,
    homebrew: Option<&HomebrewPrefix>,
) -> Vec<PathBuf> {
    let mut dirs = snapshot.path.clone();
    if let Some(prefix) = homebrew {
        for dir in [prefix.root.join("bin"), prefix.root.join("sbin")] {
            if dir.is_dir() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dedupe_paths(dirs)
}

struct PkgConfigProbe<'a> {
    program: &'a Path,
    snapshot: &'a HostEnvSnapshot,
    path_dirs: &'a [PathBuf],
    pc_path: &'a [PathBuf],
}

impl PkgConfigProbe<'_> {
    fn command(&self, args: &[&str]) -> Option<std::process::Output> {
        let mut command = Command::new(self.program);
        command.args(args);
        if let Ok(path) = std::env::join_paths(self.path_dirs) {
            command.env("PATH", path);
        }
        if self.pc_path.is_empty() {
            command.env_remove("PKG_CONFIG_PATH");
        } else if let Ok(path) = std::env::join_paths(self.pc_path) {
            command.env("PKG_CONFIG_PATH", path);
        }
        if let Some(libdir) = &self.snapshot.pkg_config_libdir {
            command.env("PKG_CONFIG_LIBDIR", libdir);
        } else {
            command.env_remove("PKG_CONFIG_LIBDIR");
        }
        quiet_command(&mut command).output().ok()
    }

    fn exists(&self, package: &str) -> bool {
        self.command(&["--exists", package])
            .is_some_and(|output| output.status.success())
    }

    fn variable(&self, package: &str, variable: &str) -> Option<String> {
        let arg = format!("--variable={variable}");
        let output = self.command(&[&arg, package])?;
        if !output.status.success() {
            return None;
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!value.is_empty()).then_some(value)
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn path_is_under(path: &Path, root: &Path, root_canonical: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    let canonical = canonical_or_self(path);
    canonical == root_canonical || canonical.starts_with(root_canonical)
}

fn detect_parts(
    snapshot: &HostEnvSnapshot,
    homebrew: Option<HomebrewPrefix>,
    rejected_prefixes: Vec<RejectedPrefix>,
) -> HostEnvironment {
    let path_dirs = effective_path_dirs(snapshot, homebrew.as_ref());
    let mut tool_errors = Vec::new();
    let (resolved_cc, cc_error) = resolve_tool_value(snapshot.cc.as_ref(), "CC", "cc", &path_dirs);
    let (resolved_cxx, cxx_error) =
        resolve_tool_value(snapshot.cxx.as_ref(), "CXX", "clang++", &path_dirs);
    if let Some(error) = cc_error {
        tool_errors.push(error);
    }
    if let Some(error) = cxx_error {
        tool_errors.push(error);
    }

    let (pkg_config, pkg_config_error) = if snapshot
        .pkg_config
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        resolve_tool_value(
            snapshot.pkg_config.as_ref(),
            "PKG_CONFIG",
            "pkg-config",
            &path_dirs,
        )
    } else {
        let mut found = None;
        for name in ["pkg-config", "pkgconf"] {
            if let Some(path) = find_in_dirs(name, &path_dirs) {
                found = Some(path);
                break;
            }
        }
        (found, None)
    };

    let base_pkg_config_path = dedupe_paths(snapshot.pkg_config_path.iter().cloned());
    let mut missing_packages: Vec<String> = Vec::new();
    let mut pkg_config_path = base_pkg_config_path.clone();
    let mut uses_homebrew = false;
    let mut library_dirs: Vec<PathBuf> = Vec::new();
    let mut include_dirs: Vec<PathBuf> = Vec::new();

    if let Some(program) = &pkg_config {
        let baseline = PkgConfigProbe {
            program,
            snapshot,
            path_dirs: &path_dirs,
            pc_path: &base_pkg_config_path,
        };
        for package in MEDIA_PACKAGES {
            if !baseline.exists(package) {
                missing_packages.push(package.to_string());
            }
        }
        if !missing_packages.is_empty() {
            if let Some(prefix) = &homebrew {
                let mut candidate = base_pkg_config_path.clone();
                for dir in &prefix.pkg_config_dirs {
                    if !candidate.contains(dir) {
                        candidate.push(dir.clone());
                    }
                }
                if candidate != base_pkg_config_path {
                    let probe = PkgConfigProbe {
                        program,
                        snapshot,
                        path_dirs: &path_dirs,
                        pc_path: &candidate,
                    };
                    let still_missing: Vec<String> = MEDIA_PACKAGES
                        .iter()
                        .filter(|package| !probe.exists(package))
                        .map(|package| (*package).to_string())
                        .collect();
                    pkg_config_path = candidate;
                    missing_packages = still_missing;
                }
            }
        }
        if let Some(prefix) = &homebrew {
            let probe = PkgConfigProbe {
                program,
                snapshot,
                path_dirs: &path_dirs,
                pc_path: &pkg_config_path,
            };
            let root_canonical = canonical_or_self(&prefix.root);
            for package in MEDIA_PACKAGES {
                if missing_packages.iter().any(|missing| missing == package) {
                    continue;
                }
                if let Some(libdir) = probe.variable(package, "libdir") {
                    let path = PathBuf::from(libdir);
                    if path_is_under(&path, &prefix.root, &root_canonical) {
                        uses_homebrew = true;
                        if path.is_dir() && !library_dirs.contains(&path) {
                            library_dirs.push(path);
                        }
                    }
                }
                if let Some(includedir) = probe.variable(package, "includedir") {
                    let path = PathBuf::from(includedir);
                    if path_is_under(&path, &prefix.root, &root_canonical)
                        && path.is_dir()
                        && !include_dirs.contains(&path)
                    {
                        include_dirs.push(path);
                    }
                }
            }
            if uses_homebrew {
                let lib_fallback = prefix.root.join("lib");
                if library_dirs.is_empty() && lib_fallback.is_dir() {
                    library_dirs.push(lib_fallback);
                }
                let include_fallback = prefix.root.join("include");
                if include_dirs.is_empty() && include_fallback.is_dir() {
                    include_dirs.push(include_fallback);
                }
            }
        }
    } else {
        missing_packages = MEDIA_PACKAGES
            .iter()
            .map(|package| (*package).to_string())
            .collect();
    }

    HostEnvironment {
        snapshot: snapshot.clone(),
        homebrew,
        rejected_prefixes,
        path_dirs,
        resolved_cc,
        resolved_cxx,
        pkg_config,
        pkg_config_error,
        tool_errors,
        pkg_config_path,
        missing_packages,
        library_dirs,
        include_dirs,
        uses_homebrew,
    }
}

/// The effective PATH with a validated Homebrew prefix appended. Filesystem-only discovery used
/// by the Python and Zig search paths.
pub fn process_path_dirs() -> Vec<PathBuf> {
    let snapshot = HostEnvSnapshot::from_process();
    let (homebrew, _) = detect_homebrew(&snapshot);
    effective_path_dirs(&snapshot, homebrew.as_ref())
}

/// Resolve a tool name on the effective PATH (including a validated Homebrew prefix).
pub fn resolve_on_effective_path(name: &str) -> Option<PathBuf> {
    find_in_dirs(name, &process_path_dirs())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-host-env-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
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

    #[cfg(unix)]
    fn write_executable(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_elf(path: &Path, machine: u16) {
        let mut bytes = vec![0u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[6] = 1;
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[cfg(unix)]
    fn fake_pkg_config(root: &Path, default_pc_dir: &Path) -> PathBuf {
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "--exists" ]; then
  pkg="$2"
  if [ -n "${{PKG_CONFIG_PATH:-}}" ]; then dirs="$PKG_CONFIG_PATH"; else dirs="{default}"; fi
  old="$IFS"; IFS=:
  for d in $dirs; do [ -n "$d" ] && [ -f "$d/$pkg.pc" ] && exit 0; done
  IFS="$old"; exit 1
fi
if [ "${{1#--variable=}}" != "$1" ]; then
  var="${{1#--variable=}}"; pkg="$2"
  if [ -n "${{PKG_CONFIG_PATH:-}}" ]; then dirs="$PKG_CONFIG_PATH"; else dirs="{default}"; fi
  old="$IFS"; IFS=:
  for d in $dirs; do
    if [ -n "$d" ] && [ -f "$d/$pkg.pc" ]; then
      IFS="$old"
      if [ -f "$d/$pkg.$var" ]; then /bin/cat "$d/$pkg.$var"; exit 0; fi
      exit 1
    fi
  done
  IFS="$old"; exit 1
fi
exit 1
"#,
            default = default_pc_dir.display()
        );
        let path = root.join("bin").join("pkg-config");
        write_executable(&path, &script);
        path
    }

    fn write_package(dir: &Path, package: &str, libdir: &Path, includedir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{package}.pc")), "Name: test\n").unwrap();
        fs::write(
            dir.join(format!("{package}.libdir")),
            libdir.display().to_string(),
        )
        .unwrap();
        fs::write(
            dir.join(format!("{package}.includedir")),
            includedir.display().to_string(),
        )
        .unwrap();
    }

    fn write_all_packages(dir: &Path, libdir: &Path, includedir: &Path) {
        for package in MEDIA_PACKAGES {
            write_package(dir, package, libdir, includedir);
        }
    }

    fn snapshot_for(root: &Path, path_bin: &Path, prefix: Option<&Path>) -> HostEnvSnapshot {
        HostEnvSnapshot {
            home: Some(root.join("home")),
            path: vec![path_bin.to_path_buf()],
            homebrew_prefix: prefix.map(Path::to_path_buf),
            ..HostEnvSnapshot::default()
        }
    }

    #[test]
    fn a_working_system_pkg_config_is_preserved_without_using_homebrew() {
        let root = TempDir::new("system");
        let sys_pc = root.path().join("system-pc");
        write_all_packages(&sys_pc, Path::new("/usr/lib"), Path::new("/usr/include"));
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);

        let prefix = root.path().join("brew");
        fs::create_dir_all(prefix.join("lib/pkgconfig")).unwrap();
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("lib")).unwrap();
        fs::create_dir_all(prefix.join("include")).unwrap();
        write_elf(&prefix.join("bin/pkg-config"), 62);
        write_all_packages(
            &prefix.join("lib/pkgconfig"),
            &prefix.join("lib"),
            &prefix.join("include"),
        );

        let snapshot = snapshot_for(root.path(), &bin, Some(&prefix));
        let host = HostEnvironment::detect_with(&snapshot);
        assert!(
            host.missing_packages.is_empty(),
            "{:?}",
            host.missing_packages
        );
        assert!(!host.uses_homebrew);
        assert!(host.library_dirs.is_empty());
        assert!(
            host.pkg_config_path.is_empty(),
            "system resolution must not add Homebrew pkg-config paths: {:?}",
            host.pkg_config_path
        );
        assert!(
            host.path_dirs.iter().any(|dir| dir == &prefix.join("bin")),
            "the validated Homebrew bin directory is appended for missing tools"
        );
        assert!(host.runtime_library_env().is_none());
    }

    #[test]
    fn a_missing_system_media_package_falls_back_to_a_validated_homebrew_prefix() {
        let root = TempDir::new("homebrew");
        let sys_pc = root.path().join("system-pc");
        fs::create_dir_all(&sys_pc).unwrap();
        write_package(
            &sys_pc,
            "opus",
            Path::new("/usr/lib"),
            Path::new("/usr/include"),
        );
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);

        let prefix = root.path().join("brew");
        for dir in ["lib/pkgconfig", "bin", "lib", "include"] {
            fs::create_dir_all(prefix.join(dir)).unwrap();
        }
        write_elf(&prefix.join("bin/pkg-config"), 62);
        write_all_packages(
            &prefix.join("lib/pkgconfig"),
            &prefix.join("lib"),
            &prefix.join("include"),
        );

        let mut snapshot = snapshot_for(root.path(), &bin, Some(&prefix));
        snapshot.ld_library_path = vec![PathBuf::from("/user/lib")];
        let host = HostEnvironment::detect_with(&snapshot);
        assert!(
            host.missing_packages.is_empty(),
            "{:?}",
            host.missing_packages
        );
        assert!(host.uses_homebrew);
        assert_eq!(host.library_dirs, vec![prefix.join("lib")]);
        assert_eq!(host.include_dirs, vec![prefix.join("include")]);
        assert_eq!(host.pkg_config_path, vec![prefix.join("lib/pkgconfig")]);
        let overrides: std::collections::BTreeMap<_, _> =
            host.env_overrides().into_iter().collect();
        assert_eq!(
            overrides.get("PKG_CONFIG_PATH").map(String::as_str),
            Some(prefix.join("lib/pkgconfig").to_string_lossy().as_ref())
        );
        let (_, loader) = host.runtime_library_env().expect("Homebrew loader path");
        assert_eq!(
            loader,
            format!("/user/lib:{}", prefix.join("lib").display())
        );
        assert_eq!(
            host.media_ldflags(),
            vec![
                format!("-L{}", prefix.join("lib").display()),
                format!("-Wl,-rpath,{}", prefix.join("lib").display())
            ]
        );
    }

    #[test]
    fn wrong_architecture_homebrew_prefix_is_rejected_with_a_named_reason() {
        let root = TempDir::new("wrong-arch");
        let sys_pc = root.path().join("system-pc");
        fs::create_dir_all(&sys_pc).unwrap();
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);

        let prefix = root.path().join("brew");
        fs::create_dir_all(prefix.join("lib/pkgconfig")).unwrap();
        write_elf(&prefix.join("bin/pkg-config"), 183);

        let snapshot = snapshot_for(root.path(), &bin, Some(&prefix));
        let host = HostEnvironment::detect_with(&snapshot);
        assert!(host.homebrew.is_none());
        assert_eq!(host.rejected_prefixes.len(), 1);
        assert!(
            host.rejected_prefixes[0].reason.contains("ELF machine 183"),
            "{:?}",
            host.rejected_prefixes
        );
        assert_eq!(host.missing_packages.len(), MEDIA_PACKAGES.len());
        assert!(host.library_dirs.is_empty());
        assert!(host.pkg_config_path.is_empty());
    }

    #[test]
    fn an_explicit_homebrew_prefix_is_not_replaced_by_a_standard_prefix() {
        let root = TempDir::new("explicit");
        let sys_pc = root.path().join("system-pc");
        fs::create_dir_all(&sys_pc).unwrap();
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);

        let snapshot_home = root.path().join("home");
        let home_prefix = snapshot_home.join(".linuxbrew");
        fs::create_dir_all(home_prefix.join("lib/pkgconfig")).unwrap();
        write_elf(&home_prefix.join("bin/pkg-config"), 62);
        let explicit = root.path().join("explicit-brew");
        fs::create_dir_all(explicit.join("lib/pkgconfig")).unwrap();
        write_elf(&explicit.join("bin/pkg-config"), 183);

        let snapshot = snapshot_for(root.path(), &bin, Some(&explicit));
        let host = HostEnvironment::detect_with(&snapshot);
        assert!(host.homebrew.is_none());
        assert_eq!(host.rejected_prefixes.len(), 1);
        assert_eq!(host.rejected_prefixes[0].path, explicit);
        assert!(
            host.path_dirs
                .iter()
                .all(|dir| !dir.starts_with(&home_prefix)),
            "the rejected explicit prefix must not fall back to the home prefix"
        );
    }

    #[test]
    fn an_explicit_pkg_config_override_is_honoured_and_missing_override_is_reported() {
        let root = TempDir::new("explicit-pkg");
        let sys_pc = root.path().join("system-pc");
        write_all_packages(&sys_pc, Path::new("/usr/lib"), Path::new("/usr/include"));
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);
        let mut snapshot = snapshot_for(root.path(), &bin, None);
        snapshot.pkg_config = Some(OsString::from("xc2-missing-pkg-config"));
        let host = HostEnvironment::detect_with(&snapshot);
        assert!(host.pkg_config.is_none());
        assert!(
            host.pkg_config_error
                .as_deref()
                .is_some_and(|error| error.contains("xc2-missing-pkg-config")),
            "{:?}",
            host.pkg_config_error
        );
        assert_eq!(host.missing_packages.len(), MEDIA_PACKAGES.len());
    }

    #[test]
    fn repeated_and_empty_pkg_config_path_entries_are_normalized_without_reordering() {
        let root = TempDir::new("pc-normalize");
        let sys_pc = root.path().join("system-pc");
        write_all_packages(&sys_pc, Path::new("/usr/lib"), Path::new("/usr/include"));
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);
        let first = root.path().join("first-pc");
        let second = root.path().join("second-pc");
        let mut snapshot = snapshot_for(root.path(), &bin, None);
        snapshot.pkg_config_path =
            vec![first.clone(), second.clone(), first.clone(), second.clone()];
        let host = HostEnvironment::detect_with(&snapshot);
        assert_eq!(host.pkg_config_path, vec![first, second]);
        let overrides: std::collections::BTreeMap<_, _> =
            host.env_overrides().into_iter().collect();
        let value = overrides
            .get("PKG_CONFIG_PATH")
            .expect("normalized PKG_CONFIG_PATH override");
        assert_eq!(value.matches(':').count(), 1, "{value}");
        assert!(!value.contains("::"), "{value}");
    }

    #[test]
    fn explicit_pkg_config_path_entries_stay_before_homebrew_directories() {
        let root = TempDir::new("pc-order");
        let user_pc = root.path().join("user-pc");
        write_package(
            &user_pc,
            "opus",
            Path::new("/user/lib"),
            Path::new("/user/include"),
        );
        let sys_pc = root.path().join("system-pc");
        fs::create_dir_all(&sys_pc).unwrap();
        let bin = root.path().join("bin");
        fake_pkg_config(root.path(), &sys_pc);

        let prefix = root.path().join("brew");
        for dir in ["lib/pkgconfig", "bin", "lib", "include"] {
            fs::create_dir_all(prefix.join(dir)).unwrap();
        }
        write_elf(&prefix.join("bin/pkg-config"), 62);
        write_all_packages(
            &prefix.join("lib/pkgconfig"),
            &prefix.join("lib"),
            &prefix.join("include"),
        );

        let mut snapshot = snapshot_for(root.path(), &bin, Some(&prefix));
        snapshot.pkg_config_path = vec![user_pc.clone()];
        let host = HostEnvironment::detect_with(&snapshot);
        assert!(
            host.missing_packages.is_empty(),
            "{:?}",
            host.missing_packages
        );
        assert_eq!(host.pkg_config_path.first(), Some(&user_pc));
        assert!(
            host.pkg_config_path.contains(&prefix.join("lib/pkgconfig")),
            "{:?}",
            host.pkg_config_path
        );
    }
}
