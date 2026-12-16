// SPDX-License-Identifier: GPL-3.0-or-later
//! Native setup doctor.
//!
//! Upstream `doctor.ps1` checks a Windows toolchain. The native path cannot use that answer: it
//! needs a native Python, a native Linux ELF Zig, enough room in the XDG data/cache filesystems,
//! the player's own dump and (for a resume) a completed lift. This module reports each fact as a
//! [`DoctorCheck`]; the orchestrator turns the first blocking check into a concrete
//! [`SetupFailure`] reason. Nothing here writes to the install.
//!
//! The doctor deliberately has no "fall back to Windows" branch. A Windows `python.exe` or
//! `zig.exe` found beside a package is reported as unusable, not executed under Proton.

use std::fs;
use std::path::{Path, PathBuf};

use super::cache::lift_is_reusable;
use super::host_env::HostEnvironment;
use super::native_link::is_elf;
use super::orchestrator::SetupFailure;
use super::GameInput;

/// Minimum free space below which Setup refuses to start. A lift plus objects is several GiB;
/// the exact figure is a guard rail, not a measured requirement.
pub const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Memory assumed per compile job when warning about `--jobs`. The upstream engine makes the same
/// observation (out-of-memory compiles) but does not enforce a number; this is a warning only.
pub const MEMORY_PER_JOB_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorCheck {
    pub id: &'static str,
    pub title: &'static str,
    pub ok: bool,
    /// Informational even when the fact is not ideal (e.g. a readable lift manifest is absent
    /// before the lift step, DLC is optional).
    pub warning: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
    pub reason: Option<SetupFailure>,
    pub jobs: u32,
    pub warnings: Vec<String>,
    pub python: Option<PathBuf>,
    pub zig: Option<PathBuf>,
    pub free_data_bytes: Option<u64>,
    pub free_cache_bytes: Option<u64>,
}

/// Every input the doctor reads. Paths are explicit so tests never consult the host's real
/// filesystem except under a /tmp fixture.
#[derive(Clone, Debug)]
pub struct DoctorInputs<'a> {
    pub host_is_linux: bool,
    /// The compile target. The native ELF target links with the host C++ toolchain and does not
    /// require the Windows-target Zig adapter, so the Zig check is not a failure reason there.
    pub build_target: crate::runtime::BuildTarget,
    /// The game the install belongs to. The lift evidence differs by target (the Windows install
    /// records it in `build/install-manifest.json`, the native XB3 install in `build/lift`), so the
    /// check must ask the same question the corresponding setup step asks.
    pub game: crate::game::GameKind,
    pub python: Option<&'a Path>,
    pub search_python: bool,
    /// A bundled managed payload or existing managed venv interpreter considered only when no
    /// host interpreter was configured or found on PATH. An explicit override never uses it.
    pub fallback_python: Option<&'a Path>,
    /// Titles whose Setup never runs the upstream engine or a Python lifter do not need a native
    /// interpreter; the check still records it as not required instead of failing the machine.
    pub python_required: bool,
    pub zig: Option<&'a Path>,
    pub search_zig: bool,
    pub install_root: &'a Path,
    pub input: &'a GameInput,
    pub aoc_dir: Option<&'a Path>,
    pub data_dir: &'a Path,
    pub cache_dir: &'a Path,
    /// Test hook: pretend the data filesystem has this many free bytes.
    pub free_data_override: Option<u64>,
    /// Test hook: pretend the cache filesystem has this many free bytes.
    pub free_cache_override: Option<u64>,
    pub available_memory_override: Option<u64>,
    /// `0` means auto (`available_parallelism - 1`).
    pub jobs_override: u32,
    pub min_free_bytes: u64,
    pub memory_limit_gb: Option<u64>,
    /// Test hook: use this discovery result instead of inspecting the host environment.
    pub host_env: Option<&'a HostEnvironment>,
}

impl<'a> DoctorInputs<'a> {
    pub fn new(install_root: &'a Path, input: &'a GameInput) -> Self {
        Self {
            host_is_linux: cfg!(target_os = "linux"),
            build_target: crate::runtime::BuildTarget::WindowsGnu,
            game: crate::game::GameKind::Xc2,
            python: None,
            search_python: true,
            fallback_python: None,
            python_required: true,
            zig: None,
            search_zig: true,
            install_root,
            input,
            aoc_dir: None,
            data_dir: Path::new("."),
            cache_dir: Path::new("."),
            free_data_override: None,
            free_cache_override: None,
            available_memory_override: None,
            jobs_override: 0,
            min_free_bytes: MIN_FREE_BYTES,
            memory_limit_gb: None,
            host_env: None,
        }
    }
}

/// Find a native Linux Python. An explicit interpreter is authoritative: a missing file or a
/// Windows `python.exe` is rejected without falling back to PATH.
pub fn find_native_python(explicit: Option<&Path>, search_path: bool) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return (path.is_file() && is_elf(path)).then(|| path.to_path_buf());
    }
    if !search_path {
        return None;
    }
    for dir in super::host_env::process_path_dirs() {
        for name in ["python3", "python"] {
            let candidate = dir.join(name);
            if candidate.is_file() && is_elf(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Find a native Linux Zig. An explicit path is authoritative, and a PE `zig.exe` is never
/// substituted by a PATH search.
pub fn find_native_zig(explicit: Option<&Path>, search_path: bool) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return (path.is_file() && is_elf(path)).then(|| path.to_path_buf());
    }
    if !search_path {
        return None;
    }
    for dir in super::host_env::process_path_dirs() {
        let candidate = dir.join("zig");
        if candidate.is_file() && is_elf(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Read the 64-hex Build ID from NSO0 offset 0x40, or `None` for a non-NSO file.
pub fn read_nso_build_id(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 0x60];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != b"NSO0" {
        return None;
    }
    Some(
        header[0x40..0x60]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

fn auto_jobs(budget_bytes: Option<u64>) -> u32 {
    let cpu = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).max(1) as u32)
        .unwrap_or(1);
    let by_memory = budget_bytes.map(|budget| {
        (budget / MEMORY_PER_JOB_BYTES)
            .clamp(1, 32)
            .min(u32::MAX as u64) as u32
    });
    by_memory.map_or(cpu, |memory| cpu.min(memory)).clamp(1, 32)
}

/// The cgroup v2 or v1 memory limit, if the container/desktop sets one. `max`/unlimited is
/// reported as `None` so it never constrains the budget.
///
/// Linux-only: other hosts have no cgroup file, and the doctor must not guess a limit.
#[cfg(target_os = "linux")]
fn cgroup_memory_limit() -> Option<u64> {
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let text = text.trim();
        if text == "max" || text.is_empty() {
            continue;
        }
        if let Ok(bytes) = text.parse::<u64>() {
            // cgroup v1 uses a huge sentinel for "unlimited".
            if bytes < (1_u64 << 60) {
                return Some(bytes);
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn cgroup_memory_limit() -> Option<u64> {
    None
}

/// `min(config/24 GiB default, MemAvailable, cgroup limit)`.
fn effective_memory_budget(config_gb: Option<u64>, available: Option<u64>) -> u64 {
    let config = config_gb.unwrap_or(24).saturating_mul(1024 * 1024 * 1024);
    let mut budget = config;
    if let Some(available) = available {
        budget = budget.min(available);
    }
    if let Some(cgroup) = cgroup_memory_limit() {
        budget = budget.min(cgroup);
    }
    budget
}

/// Linux-only `/proc/meminfo` probe. Other hosts fall back to the caller's configured/overridden
/// budget instead of inventing available memory.
#[cfg(target_os = "linux")]
fn available_memory_bytes() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib * 1024);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn available_memory_bytes() -> Option<u64> {
    None
}

/// Free bytes on the filesystem that owns `path`, walking up to an existing ancestor.
#[cfg(unix)]
pub fn free_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut candidate = path.to_path_buf();
    loop {
        if let Ok(c_path) = CString::new(candidate.as_os_str().as_bytes()) {
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
            if rc == 0 {
                return Some(stat.f_bavail.saturating_mul(stat.f_frsize));
            }
        }
        if !candidate.pop() || candidate.as_os_str().is_empty() {
            return None;
        }
    }
}

#[cfg(not(unix))]
pub fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

fn exefs_and_romfs(input: &GameInput) -> Option<(PathBuf, PathBuf)> {
    match input {
        GameInput::Exefs { exefs, romfs } => Some((exefs.clone(), romfs.clone())),
        GameInput::Dump(root) => {
            let direct = root.join("exefs");
            if direct.is_dir() {
                Some((direct, root.join("romfs")))
            } else {
                // Upstream accepts a dump split into base/ and updates/.
                Some((
                    root.join("base").join("exefs"),
                    root.join("base").join("romfs"),
                ))
            }
        }
        GameInput::Nup(_) => None,
    }
}

fn is_wine_junction(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn check_dump(input: &GameInput, exefs: &Path, romfs: &Path, install_root: &Path) -> DoctorCheck {
    if let GameInput::Nup(path) = input {
        let ok = path.is_file() && fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false);
        return DoctorCheck {
            id: "dump",
            title: "Game dump",
            ok,
            warning: false,
            detail: if ok {
                format!("{} is a readable .nup archive", path.display())
            } else {
                format!(
                    "{} is missing or empty; select a .nup file or an ExeFS/RomFS dump",
                    path.display()
                )
            },
        };
    }

    let main = exefs.join("main");
    let main_readable = main.is_file();
    let build_id = if main_readable {
        read_nso_build_id(&main)
    } else {
        None
    };
    let romfs_ok = romfs.is_dir();
    let junction = !main_readable && (is_wine_junction(exefs) || is_wine_junction(&main));
    let lift_complete = lift_is_reusable(install_root);

    if main_readable && build_id.is_none() {
        return DoctorCheck {
            id: "dump",
            title: "Game dump",
            ok: false,
            warning: false,
            detail: format!(
                "{} is not an NSO0 module (missing NSO0 magic); the dump is not a Xenoblade NS2 ExeFS",
                main.display()
            ),
        };
    }
    if junction && lift_complete {
        return DoctorCheck {
            id: "dump",
            title: "Game dump",
            ok: true,
            warning: true,
            detail: format!(
                "{} looks like a Wine ExeFS junction and its modules are unreadable from native Linux; the completed lift manifest is trusted (reference behaviour), and inputs are rechecked when the junction becomes readable",
                exefs.display()
            ),
        };
    }
    let ok = (main_readable || lift_complete) && romfs_ok;
    let detail = if ok {
        match build_id {
            Some(id) => format!(
                "{} (Build ID {id}) and {} are present{}{}",
                main.display(),
                romfs.display(),
                if junction {
                    "; the ExeFS link is not readable natively but the lift manifest is complete"
                } else {
                    ""
                },
                if romfs_ok { "" } else { "; romfs is missing" }
            ),
            None => format!(
                "{} is present via the completed lift manifest; {}",
                exefs.display(),
                if romfs_ok {
                    "romfs is present"
                } else {
                    "romfs is missing"
                }
            ),
        }
    } else if !romfs_ok {
        format!(
            "{} is missing; the dump must include romfs/",
            romfs.display()
        )
    } else {
        format!(
            "{} is missing; the dump must include exefs/main (or a completed lift manifest for a Wine junction)",
            main.display()
        )
    };
    DoctorCheck {
        id: "dump",
        title: "Game dump",
        ok,
        warning: false,
        detail,
    }
}

#[cfg(test)]
fn executable_on_path(name: &str) -> bool {
    super::host_env::resolve_on_effective_path(name).is_some()
}

/// The host tools and development packages the shared runtime build needs. Detected before the
/// lift so a missing CMake, Ninja, compiler or media decoder header stops Setup with a concrete
/// message instead of failing after a long recompile.
fn check_native_runtime_tools(host: &HostEnvironment) -> DoctorCheck {
    let mut missing: Vec<String> = Vec::new();
    for tool in ["cmake", "ninja"] {
        if host.resolve_tool(tool).is_none() {
            missing.push(tool.to_string());
        }
    }
    if host.resolved_cc.is_none() {
        missing.push(host.missing_tool_label(host.snapshot.cc.as_deref(), "cc"));
    }
    if host.resolved_cxx.is_none() {
        missing.push(host.missing_tool_label(host.snapshot.cxx.as_deref(), "clang++"));
    }
    if host.pkg_config.is_none() {
        missing.push(host.missing_tool_label(host.snapshot.pkg_config.as_deref(), "pkg-config"));
    }
    for package in &host.missing_packages {
        missing.push(format!("{package} development files"));
    }
    let ok = missing.is_empty();
    let pkg_config = match (&host.pkg_config, &host.pkg_config_error) {
        (Some(path), _) => path.display().to_string(),
        (None, Some(error)) => error.clone(),
        (None, None) => "not found".to_string(),
    };
    let search = host.pkg_config_search_display();
    let detail = if ok {
        let mut parts = vec![format!(
            "CMake, Ninja, the C/C++ compiler and the media decoder development packages are available (pkg-config {pkg_config}; search path {search})"
        )];
        if let Some(prefix) = &host.homebrew {
            if host.uses_homebrew {
                parts.push(format!(
                    "the media packages resolve from Homebrew at {}",
                    prefix.root.display()
                ));
            } else {
                parts.push(format!(
                    "Homebrew at {} is available for missing host tools",
                    prefix.root.display()
                ));
            }
        }
        parts.join("; ")
    } else {
        let mut parts = vec![format!("missing {}", missing.join(", "))];
        parts.push(format!("pkg-config: {pkg_config}"));
        parts.push(format!("search path: {search}"));
        if !host.tool_errors.is_empty() {
            parts.push(host.tool_errors.join("; "));
        }
        if !host.rejected_prefixes.is_empty() {
            let reasons = host
                .rejected_prefixes
                .iter()
                .map(|rejected| format!("{} ({})", rejected.path.display(), rejected.reason))
                .collect::<Vec<_>>()
                .join("; ");
            parts.push(format!("unusable Homebrew prefix: {reasons}"));
        } else if host.homebrew.is_none() {
            parts.push(
                "no supported Homebrew prefix was found (the standard Linux Homebrew locations or ~/.linuxbrew)"
                    .into(),
            );
        }
        parts.push(
            "install them (for example the CMake, Ninja, clang and libopus/libvpx/libvorbis/libogg/libdav1d development packages) and run Setup again"
                .into(),
        );
        parts.join("; ")
    };
    DoctorCheck {
        id: "native-runtime",
        title: "Native runtime build tools",
        ok,
        warning: false,
        detail,
    }
}

fn check_dlc(
    game: crate::game::GameKind,
    input: &GameInput,
    install_root: &Path,
    aoc_dir: Option<&Path>,
) -> DoctorCheck {
    if let Some(dir) = aoc_dir {
        return DoctorCheck {
            id: "dlc",
            title: "Add-on content",
            ok: dir.is_dir(),
            warning: true,
            detail: if dir.is_dir() {
                format!("{} is present and will be linked", dir.display())
            } else {
                format!(
                    "the configured add-on folder {} does not exist; base game setup continues",
                    dir.display()
                )
            },
        };
    }
    if game == crate::game::GameKind::Xcx {
        return check_xcx_dlc(input, install_root);
    }
    let found = crate::setup::addon_dirs_for_input(input, install_root)
        .into_iter()
        .find(|dir| dir.is_dir());
    DoctorCheck {
        id: "dlc",
        title: "Add-on content",
        ok: true,
        warning: found.is_none(),
        detail: match found {
            Some(dir) => format!(
                "add-on content was found at {} and will be linked when present",
                dir.display()
            ),
            None => "no add-on content folder was found; add-on content is optional".into(),
        },
    }
}

/// XBX keeps the add-on titles beside the extracted `base/` tree (`nup_dump/dlc/<title>/romfs`),
/// not under `<dump_root>/dlc`. The same folder must be found whether Setup receives the dump
/// root, the extracted `base/` folder, or the resumed install-root ExeFS view. The runtime reads
/// that folder through `NXRT_AOC_DIR`; this check only reports it.
fn check_xcx_dlc(input: &GameInput, install_root: &Path) -> DoctorCheck {
    let found = crate::setup::addon_dirs_for_input(input, install_root)
        .into_iter()
        .find(|dir| dir.is_dir());
    DoctorCheck {
        id: "dlc",
        title: "Add-on content",
        ok: true,
        warning: found.is_none(),
        detail: match found {
            Some(dir) => format!(
                "add-on content was found at {}; the runtime will read it",
                dir.display()
            ),
            None => "no add-on content folder was found; it is optional".into(),
        },
    }
}

/// Evaluate every native prerequisite. The first non-warning failure sets `reason`.
pub fn evaluate_doctor(inputs: &DoctorInputs<'_>) -> DoctorReport {
    let mut checks = Vec::new();
    let mut warnings = Vec::new();
    let mut reason = None;

    let configured_python = inputs.python.filter(|path| !path.as_os_str().is_empty());
    let host_python = find_native_python(configured_python, inputs.search_python);
    let fallback_python = configured_python
        .is_none()
        .then_some(inputs.fallback_python)
        .flatten()
        .filter(|path| !path.as_os_str().is_empty() && path.is_file() && is_elf(path));
    let python_from_fallback = host_python.is_none() && fallback_python.is_some();
    let python = host_python.or_else(|| fallback_python.map(Path::to_path_buf));
    let python_ok = inputs.host_is_linux && (python.is_some() || !inputs.python_required);
    checks.push(DoctorCheck {
        id: "python",
        title: "Native Python",
        ok: python_ok,
        warning: false,
        detail: match (&python, configured_python, inputs.host_is_linux, inputs.python_required) {
            (Some(path), _, true, _) if python_from_fallback => format!(
                "{} is a verified managed Python interpreter candidate for the native Linux payload",
                path.display()
            ),
            (Some(path), _, true, _) => format!("{} is a native Linux executable", path.display()),
            (None, Some(path), true, true) => format!(
                "the configured interpreter {} is missing or not a native Linux ELF executable; a Windows python.exe is not executed under Proton and PATH is not searched over an explicit override",
                path.display()
            ),
            (None, None, true, false) | (None, Some(_), true, false) => {
                "not required: this title's Setup does not run the upstream engine or a Python lifter".into()
            }
            (None, None, true, true) => "no native Linux Python (python3) was found and no managed Python payload is available; a Windows python.exe is not executed under Proton".into(),
            (_, _, false, _) => "the native setup engine requires a Linux host".into(),
        },
    });
    if !python_ok && reason.is_none() {
        reason = Some(if !inputs.host_is_linux {
            SetupFailure::UnsupportedHost
        } else if configured_python.is_some_and(|path| path.exists()) {
            SetupFailure::NotElf
        } else {
            SetupFailure::PythonMissing
        });
    }

    let zig = find_native_zig(inputs.zig, inputs.search_zig);
    let configured_zig = inputs.zig.filter(|path| path.exists());
    if inputs.build_target == crate::runtime::BuildTarget::LinuxGnu {
        // The native ELF target is linked by the build script with the host C++ toolchain; the
        // Windows-target Zig adapter is not involved. The script and its runtime archives are
        // probed by `probe_native_build` before the link step, so a missing Zig is not a reason
        // to reject this machine.
        checks.push(DoctorCheck {
            id: "zig",
            title: "Native Zig compiler",
            ok: true,
            warning: false,
            detail: "not required for the native ELF target (host C++ link)".into(),
        });
    } else {
        let zig_ok = inputs.host_is_linux && zig.is_some();
        let zig_reason = if !inputs.host_is_linux {
            SetupFailure::UnsupportedHost
        } else if zig.is_none() && configured_zig.is_some() {
            SetupFailure::NotElf
        } else {
            SetupFailure::MissingZig
        };
        checks.push(DoctorCheck {
            id: "zig",
            title: "Native Zig compiler",
            ok: zig_ok,
            warning: false,
            detail: match (&zig, configured_zig) {
                (Some(path), _) => format!("{} is a native Linux ELF Zig", path.display()),
                (None, Some(path)) => format!(
                    "{} is not a native Linux ELF executable; a Windows zig.exe under Wine/Proton is not a fallback",
                    path.display()
                ),
                (None, None) => "no native Linux Zig was found on PATH; install Zig or configure its path. Windows zig.exe under Wine/Proton is not a fallback".into(),
            },
        });
        if !zig_ok && reason.is_none() {
            reason = Some(zig_reason);
        }
    }

    // Every native Linux target compiles the shared runtime, so the host C++ toolchain and its
    // codec development files are a Setup prerequisite for each of them, XB1 included.
    if inputs.build_target == crate::runtime::BuildTarget::LinuxGnu && inputs.host_is_linux {
        let detected = if inputs.host_env.is_none() {
            Some(HostEnvironment::detect())
        } else {
            None
        };
        let host = inputs
            .host_env
            .or(detected.as_ref())
            .expect("doctor host environment is present");
        let check = check_native_runtime_tools(host);
        let ok = check.ok;
        checks.push(check);
        if !ok && reason.is_none() {
            reason = Some(SetupFailure::NativeBuild);
        }
    }

    let free_data = inputs
        .free_data_override
        .or_else(|| free_bytes(inputs.data_dir));
    let free_cache = inputs
        .free_cache_override
        .or_else(|| free_bytes(inputs.cache_dir));
    let mut disk_detail = Vec::new();
    let mut disk_ok = true;
    for (label, value, path) in [
        ("data", free_data, inputs.data_dir),
        ("cache", free_cache, inputs.cache_dir),
    ] {
        match value {
            Some(bytes) if bytes >= inputs.min_free_bytes => {
                disk_detail.push(format!(
                    "{label} ({}): {:.1} GiB free",
                    path.display(),
                    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
                ));
            }
            Some(bytes) => {
                disk_ok = false;
                disk_detail.push(format!(
                    "{label} ({}): only {:.1} GiB free, at least {:.1} GiB required",
                    path.display(),
                    bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    inputs.min_free_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
                ));
            }
            None => disk_detail.push(format!(
                "{label} ({}): free space could not be read",
                path.display()
            )),
        }
    }
    checks.push(DoctorCheck {
        id: "disk",
        title: "Disk space",
        ok: disk_ok,
        warning: false,
        detail: disk_detail.join("; "),
    });
    if !disk_ok && reason.is_none() {
        reason = Some(SetupFailure::DiskSpace);
    }

    if let Some((exefs, romfs)) = exefs_and_romfs(inputs.input) {
        let dump = check_dump(inputs.input, &exefs, &romfs, inputs.install_root);
        if !dump.ok && reason.is_none() {
            reason = Some(SetupFailure::DumpInvalid);
        }
        checks.push(dump);
    } else if let GameInput::Nup(_) = inputs.input {
        let dump = check_dump(
            inputs.input,
            Path::new(""),
            Path::new(""),
            inputs.install_root,
        );
        if !dump.ok && reason.is_none() {
            reason = Some(SetupFailure::DumpInvalid);
        }
        checks.push(dump);
    }

    checks.push(check_dlc(
        inputs.game,
        inputs.input,
        inputs.install_root,
        inputs.aoc_dir,
    ));

    // The evidence the *matching* setup step records. XB3's lift runs inside the native link and
    // records `build/lift/<module>/module_<module>.cpp`; the Windows/XB2 path records the `lift`
    // object in `build/install-manifest.json`. Asking the wrong question made every complete XB3
    // install report "no completed lift yet" on resume, which is a fabricated diagnostic.
    let lift = match inputs.game {
        crate::game::GameKind::Xc3 => crate::setup::xb3::xb3_lift_complete(inputs.install_root),
        crate::game::GameKind::Xc2 => lift_is_reusable(inputs.install_root),
        crate::game::GameKind::Xc1 => {
            crate::setup::xb1::xb1_patched_exefs_complete(inputs.install_root)
        }
        crate::game::GameKind::Xcx => {
            crate::setup::xcx::xcx_patched_exefs_complete(inputs.install_root)
        }
    };
    checks.push(DoctorCheck {
        id: "lift",
        title: "Lift manifest",
        ok: true,
        warning: true,
        detail: if lift {
            "build/lift holds every module; lift/link are resumable".into()
        } else {
            "no completed lift yet; the lift step will run".into()
        },
    });

    let available_memory = inputs
        .available_memory_override
        .or_else(available_memory_bytes);
    let budget = effective_memory_budget(inputs.memory_limit_gb, available_memory);
    let jobs = if inputs.jobs_override > 0 {
        inputs.jobs_override
    } else {
        auto_jobs(Some(budget))
    };
    let cpu_available = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).max(1))
        .unwrap_or(1);
    let jobs_reason = if inputs.jobs_override > 0 {
        format!("explicit --jobs {}", inputs.jobs_override)
    } else {
        format!(
            "auto: {cpu_available} available CPU(s) minus one, capped by the {:.1} GiB memory budget at 2 GiB/job",
            budget as f64 / (1024.0 * 1024.0 * 1024.0)
        )
    };
    if let Some(available) = available_memory {
        let needed = jobs as u64 * MEMORY_PER_JOB_BYTES;
        if needed > budget || needed > available {
            warnings.push(format!(
                "{jobs} jobs may need about {:.1} GiB ({:.1} GiB budget, {:.1} GiB available); lower --jobs if compiles are killed",
                needed as f64 / (1024.0 * 1024.0 * 1024.0),
                budget as f64 / (1024.0 * 1024.0 * 1024.0),
                available as f64 / (1024.0 * 1024.0 * 1024.0)
            ));
        }
    }
    checks.push(DoctorCheck {
        id: "jobs",
        title: "Parallel jobs",
        ok: true,
        warning: false,
        detail: format!("{jobs} compile job(s) selected ({jobs_reason}); adjustable with --jobs"),
    });

    let ok = reason.is_none();
    DoctorReport {
        ok,
        checks,
        reason,
        jobs,
        warnings,
        python,
        zig,
        free_data_bytes: free_data,
        free_cache_bytes: free_cache,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-doctor-{}-{tag}-{}",
                std::process::id(),
                TEMP.fetch_add(1, Ordering::Relaxed)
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

    fn elf(path: &Path) {
        fs::write(path, b"\x7fELF\x02\x01\x01\x00").unwrap();
    }

    fn nso(path: &Path) {
        let mut bytes = vec![0u8; 0x60];
        bytes[..4].copy_from_slice(b"NSO0");
        for (i, byte) in bytes[0x40..0x60].iter_mut().enumerate() {
            *byte = format!("{:x}", i % 16).bytes().next().unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let exefs = root.join("dump").join("exefs");
        let romfs = root.join("dump").join("romfs");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&romfs).unwrap();
        nso(&exefs.join("main"));
        let python = root.join("python3");
        let zig = root.join("zig");
        elf(&python);
        elf(&zig);
        (python, zig, root.join("dump"))
    }

    fn inputs<'a>(
        root: &'a Path,
        input: &'a GameInput,
        python: &'a Path,
        zig: &'a Path,
    ) -> DoctorInputs<'a> {
        let mut d = DoctorInputs::new(root, input);
        d.python = Some(python);
        d.search_python = false;
        d.zig = Some(zig);
        d.search_zig = false;
        d.data_dir = root;
        d.cache_dir = root;
        d.free_data_override = Some(MIN_FREE_BYTES * 2);
        d.free_cache_override = Some(MIN_FREE_BYTES * 2);
        d.available_memory_override = Some(64 * 1024 * 1024 * 1024);
        d.memory_limit_gb = Some(24);
        d
    }

    #[test]
    fn complete_native_fixture_passes_with_jobs_and_checks() {
        let root = TempDir::new("pass");
        let (python, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let report = evaluate_doctor(&inputs(&root.0, &input, &python, &zig));
        assert!(report.ok, "{:?}", report.checks);
        assert!(report.reason.is_none());
        assert!(report.jobs >= 1);
        assert!(report.checks.iter().any(|c| c.id == "dump" && c.ok));
        assert!(report.checks.iter().any(|c| c.id == "lift"));
    }

    fn xcx_module_nso(module: &str) -> Vec<u8> {
        let profile = crate::game::GameKind::Xcx.profile();
        let build_id = profile
            .module_build_id(module)
            .or_else(|| (module == "main").then(|| profile.main_build_id()))
            .expect("the XBX profile records every module identity");
        let mut bytes = vec![0u8; 0x60];
        bytes[..4].copy_from_slice(b"NSO0");
        for index in 0..20 {
            bytes[0x40 + index] =
                u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap();
        }
        bytes
    }

    fn xcx_dump_tree(root: &Path) -> PathBuf {
        // This install is flat: `nup_dump/exefs` and `nup_dump/romfs`, with the add-on titles
        // beside them under `nup_dump/dlc`. The BaseDir `base/` shape is covered by the `.nup`
        // extraction tests.
        let nup = root.join("nup_dump");
        let exefs = nup.join("exefs");
        let romfs = nup.join("romfs");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&romfs).unwrap();
        for module in crate::game::GameKind::Xcx.profile().modules {
            fs::write(exefs.join(module), xcx_module_nso(module)).unwrap();
        }
        fs::write(romfs.join("sts.ard"), b"archive").unwrap();
        for title in ["0100453019AA9001", "0100453019AA9002"] {
            let addon = nup.join("dlc").join(title).join("romfs");
            fs::create_dir_all(&addon).unwrap();
            fs::write(addon.join("data.bin"), b"addon").unwrap();
        }
        nup
    }

    #[test]
    fn xcx_dump_and_resumed_install_report_the_same_addon_content() {
        let root = TempDir::new("xcx-dlc");
        let (python, zig, _) = fixture(&root.0);
        let nup = xcx_dump_tree(&root.0);

        let dump_input = crate::setup::install_input::restore(crate::game::GameKind::Xcx, &root.0)
            .input()
            .cloned()
            .expect("the extracted dump is a valid input");
        assert!(
            matches!(dump_input, GameInput::Dump(ref path) if path == &nup),
            "{dump_input:?}"
        );

        std::os::unix::fs::symlink(nup.join("exefs"), root.0.join("exefs")).unwrap();
        std::os::unix::fs::symlink(nup.join("romfs"), root.0.join("romfs")).unwrap();
        assert!(
            crate::setup::xcx::xcx_ingest_complete(&root.0),
            "the resumed install must expose the ingested ExeFS and sts.ard: {:?}",
            crate::setup::xcx::xcx_ingest(&root.0, &GameInput::Dump(nup.clone())).err()
        );
        let resumed = crate::setup::install_input::restore(crate::game::GameKind::Xcx, &root.0)
            .input()
            .cloned()
            .expect("the ingested install is a valid input");
        assert!(matches!(resumed, GameInput::Exefs { .. }), "{resumed:?}");

        let expected = nup.join("dlc");
        for (label, input) in [("dump", dump_input), ("resumed", resumed)] {
            let mut d = inputs(&root.0, &input, &python, &zig);
            d.game = crate::game::GameKind::Xcx;
            d.build_target = crate::runtime::BuildTarget::LinuxGnu;
            let report = evaluate_doctor(&d);
            let check = report
                .checks
                .iter()
                .find(|check| check.id == "dlc")
                .expect("dlc check");
            assert!(!check.warning, "{label}: {}", check.detail);
            assert!(
                check.detail.contains("add-on content was found"),
                "{label}: {}",
                check.detail
            );
            assert!(
                check.detail.contains(&expected.display().to_string()),
                "{label}: {}",
                check.detail
            );
        }

        // The runtime mapping is unchanged: the same folder the diagnostic names is the folder
        // `NXRT_AOC_DIR` receives.
        let paths = crate::setup::xcx::XcxPaths::new(&root.0);
        assert_eq!(paths.aoc_dir(), Some(expected));
    }

    #[test]
    fn missing_native_python_is_python_missing_not_a_windows_fallback() {
        let root = TempDir::new("python");
        let (_, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let python = root.0.join("python3");
        let mut d = inputs(&root.0, &input, &python, &zig);
        d.python = None;
        d.search_python = false;
        let report = evaluate_doctor(&d);
        assert_eq!(report.reason, Some(SetupFailure::PythonMissing));
        assert!(report.checks[0]
            .detail
            .contains("not executed under Proton"));
    }

    #[test]
    fn a_bundled_python_fallback_satisfies_the_doctor_without_a_host_interpreter() {
        let root = TempDir::new("python-fallback");
        let (python, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let mut d = inputs(&root.0, &input, &python, &zig);
        d.python = None;
        d.search_python = false;
        d.fallback_python = Some(&python);
        let report = evaluate_doctor(&d);
        assert!(report.ok, "{:?}", report.checks);
        assert_eq!(report.python.as_deref(), Some(python.as_path()));
        let check = report
            .checks
            .iter()
            .find(|check| check.id == "python")
            .expect("python check");
        assert!(check
            .detail
            .contains("managed Python interpreter candidate"));
    }

    #[test]
    fn an_explicit_python_override_is_not_replaced_by_the_bundled_payload_fallback() {
        let root = TempDir::new("python-fallback-override");
        let (python, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let explicit = root.0.join("explicit-python");
        fs::write(&explicit, b"MZ\x90\x00").unwrap();
        let mut d = inputs(&root.0, &input, &explicit, &zig);
        d.search_python = true;
        d.fallback_python = Some(&python);
        let report = evaluate_doctor(&d);
        assert_eq!(report.reason, Some(SetupFailure::NotElf));
        assert_eq!(report.python, None);
    }

    #[test]
    fn xb1_checks_the_native_runtime_build_tools() {
        let root = TempDir::new("xb1-native-tools");
        let (python, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let mut d = inputs(&root.0, &input, &python, &zig);
        d.build_target = crate::runtime::BuildTarget::LinuxGnu;
        d.game = crate::game::GameKind::Xc1;
        let report = evaluate_doctor(&d);
        // XB1 compiles the shared runtime through build_native_boot.sh, so the toolchain check
        // must run. Its result depends on the host, so only its presence is asserted here.
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.id == "native-runtime"),
            "XB1 Setup must report the native runtime build tools: {:?}",
            report.checks
        );
    }

    #[test]
    fn a_title_without_a_python_step_does_not_require_python() {
        let root = TempDir::new("no-python-xb1");
        let (_, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let python = root.0.join("python3");
        let mut d = inputs(&root.0, &input, &python, &zig);
        d.python = None;
        d.search_python = false;
        d.python_required = false;
        let report = evaluate_doctor(&d);
        assert!(report.ok, "{:?}", report.checks);
        let check = report
            .checks
            .iter()
            .find(|check| check.id == "python")
            .expect("python check");
        assert!(check.ok);
        assert!(check.detail.contains("not required"), "{}", check.detail);
    }

    #[test]
    fn an_explicit_python_or_zig_override_is_not_replaced_by_path_search() {
        let root = TempDir::new("explicit-tools");
        let (_, _, dump) = fixture(&root.0);
        let pe_python = root.0.join("python.exe");
        fs::write(&pe_python, b"MZ\x90\x00windows").unwrap();
        assert_eq!(find_native_python(Some(&pe_python), true), None);
        let pe_zig = root.0.join("zig.exe");
        fs::write(&pe_zig, b"MZ\x90\x00windows").unwrap();
        assert_eq!(find_native_zig(Some(&pe_zig), true), None);

        let input = GameInput::Dump(dump);
        let mut d = inputs(&root.0, &input, &pe_python, &pe_zig);
        d.search_python = true;
        d.search_zig = true;
        let report = evaluate_doctor(&d);
        assert_eq!(report.python, None);
        assert_eq!(report.reason, Some(SetupFailure::NotElf));
        let python_check = report
            .checks
            .iter()
            .find(|check| check.id == "python")
            .expect("python check");
        assert!(
            python_check
                .detail
                .contains(&pe_python.display().to_string()),
            "{}",
            python_check.detail
        );
        assert!(
            python_check
                .detail
                .contains("PATH is not searched over an explicit override"),
            "{}",
            python_check.detail
        );
    }

    #[test]
    fn windows_zig_is_reported_not_elf_and_never_selected() {
        let root = TempDir::new("zig-pe");
        let (python, _, dump) = fixture(&root.0);
        let zig = root.0.join("zig.exe");
        fs::write(&zig, b"MZ\x90\x00windows").unwrap();
        let input = GameInput::Dump(dump);
        let report = evaluate_doctor(&inputs(&root.0, &input, &python, &zig));
        assert_eq!(report.reason, Some(SetupFailure::NotElf));
        assert!(report.zig.is_none());
    }

    #[test]
    fn executable_on_path_accepts_a_real_tool_and_rejects_an_absent_one() {
        assert!(executable_on_path("sh"));
        assert!(!executable_on_path("xc2-definitely-not-a-host-tool"));
    }

    #[test]
    fn invalid_dump_and_low_disk_are_distinct_reasons() {
        let root = TempDir::new("reasons");
        let (python, zig, _) = fixture(&root.0);
        let exefs = root.0.join("bad").join("exefs");
        let romfs = root.0.join("bad").join("romfs");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&romfs).unwrap();
        let input = GameInput::Exefs {
            exefs: exefs.clone(),
            romfs: romfs.clone(),
        };
        let mut d = inputs(&root.0, &input, &python, &zig);
        let report = evaluate_doctor(&d);
        assert_eq!(report.reason, Some(SetupFailure::DumpInvalid));

        fs::write(exefs.join("main"), b"not an nso").unwrap();
        let report = evaluate_doctor(&d);
        assert_eq!(report.reason, Some(SetupFailure::DumpInvalid));

        nso(&exefs.join("main"));
        d.free_data_override = Some(1);
        let report = evaluate_doctor(&d);
        assert_eq!(report.reason, Some(SetupFailure::DiskSpace));
    }

    #[test]
    fn wine_junction_is_read_through_the_lift_manifest() {
        let root = TempDir::new("wine");
        let (python, zig, _) = fixture(&root.0);
        let exefs = root.0.join("exefs-link");
        let romfs = root.0.join("romfs");
        fs::create_dir_all(&romfs).unwrap();
        std::os::unix::fs::symlink(root.0.join("missing-target"), &exefs).unwrap();
        for module in super::super::native_link::EXPECTED_MODULES {
            let dir = root.0.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"//").unwrap();
        }
        fs::write(
            root.0.join("build").join("install-manifest.json"),
            b"{\"lift\":{\"main\":\"hash\"}}",
        )
        .unwrap();

        let input = GameInput::Exefs { exefs, romfs };
        let report = evaluate_doctor(&inputs(&root.0, &input, &python, &zig));
        assert!(report.ok, "{:?}", report.checks);
        let dump = report.checks.iter().find(|c| c.id == "dump").unwrap();
        assert!(dump.warning);
        assert!(dump.detail.contains("Wine ExeFS junction"));
    }

    /// A complete native XB3 install records its lift only as `build/lift/<module>` files plus
    /// `build/lift-state.json`; it has no Windows `build/install-manifest.json` `lift` object. The
    /// doctor used the XB2 rule for both and told the player "no completed lift yet" on every
    /// resume, which is a fabricated diagnostic about an artifact the target does not write.
    #[test]
    fn xb3_lift_is_recognised_from_the_native_layout_not_the_windows_manifest() {
        let root = TempDir::new("xb3-lift");
        let (python, zig, dump) = fixture(&root.0);
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("bf3.ard"), b"ard").unwrap();
        let input = GameInput::Dump(dump);

        let mut d = inputs(&root.0, &input, &python, &zig);
        d.game = crate::game::GameKind::Xc3;
        let report = evaluate_doctor(&d);
        let lift = |report: &DoctorReport| {
            report
                .checks
                .iter()
                .find(|c| c.id == "lift")
                .cloned()
                .expect("the lift check is always reported")
        };
        assert!(lift(&report).detail.contains("no completed lift yet"));

        for module in crate::game::GameKind::Xc3.profile().modules {
            let dir = root.0.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"//").unwrap();
        }
        let report = evaluate_doctor(&d);
        assert!(
            lift(&report).detail.contains("resumable"),
            "a complete XB3 lift must not be reported as missing: {:?}",
            lift(&report)
        );

        // The same tree under the XC2 rule stays "incomplete": the check is per target, not a
        // relaxed global predicate.
        d.game = crate::game::GameKind::Xc2;
        let report = evaluate_doctor(&d);
        assert!(lift(&report).detail.contains("no completed lift yet"));
    }

    #[test]
    fn automatic_jobs_is_cpu_minus_one_capped_by_the_memory_budget() {
        let root = TempDir::new("jobs");
        let (python, zig, dump) = fixture(&root.0);
        let input = GameInput::Dump(dump);
        let mut d = inputs(&root.0, &input, &python, &zig);
        d.jobs_override = 0;
        d.available_memory_override = Some(64 * 1024 * 1024 * 1024);
        d.memory_limit_gb = Some(24);
        let report = evaluate_doctor(&d);
        let cpu = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).max(1) as u32)
            .unwrap_or(1);
        // 24 GiB / 2 GiB per job = 12 jobs, capped at 32.
        assert_eq!(report.jobs, cpu.min(12).clamp(1, 32));
        d.jobs_override = 3;
        assert_eq!(evaluate_doctor(&d).jobs, 3);
    }

    #[test]
    fn a_selected_base_dump_reports_the_sibling_addon_folder() {
        let root = TempDir::new("base-dlc");
        let (python, zig, _) = fixture(&root.0);
        let dump = root.0.join("nup_dump");
        let base = dump.join("base");
        fs::create_dir_all(base.join("exefs")).unwrap();
        fs::create_dir_all(base.join("romfs")).unwrap();
        nso(&base.join("exefs").join("main"));
        let addon = dump.join("dlc").join("0100E95004038000").join("romfs");
        fs::create_dir_all(&addon).unwrap();
        fs::write(addon.join("bf2.ard"), b"addon").unwrap();
        let input = GameInput::Dump(base);
        let mut d = inputs(&root.0, &input, &python, &zig);
        d.game = crate::game::GameKind::Xc2;
        let report = evaluate_doctor(&d);
        let dlc = report
            .checks
            .iter()
            .find(|check| check.id == "dlc")
            .expect("dlc check");
        assert!(!dlc.warning, "{}", dlc.detail);
        assert!(
            dlc.detail.contains(&dump.join("dlc").display().to_string()),
            "{}",
            dlc.detail
        );
    }

    #[test]
    fn native_runtime_diagnostics_name_the_missing_inputs_exe_and_search_paths() {
        let unusable_prefix =
            std::env::temp_dir().join(format!("xc2-doctor-unusable-prefix-{}", std::process::id()));
        let host = HostEnvironment {
            snapshot: crate::setup::host_env::HostEnvSnapshot {
                pkg_config_path: vec![PathBuf::from("/explicit/pkgconfig")],
                ..Default::default()
            },
            pkg_config: None,
            pkg_config_path: vec![PathBuf::from("/explicit/pkgconfig")],
            pkg_config_error: Some(
                "PKG_CONFIG=/missing/pkg-config is not an executable on PATH".into(),
            ),
            tool_errors: vec!["CXX=/missing/clang++ is not an executable on PATH".into()],
            missing_packages: vec!["opus".into(), "dav1d".into()],
            rejected_prefixes: vec![crate::setup::host_env::RejectedPrefix {
                path: unusable_prefix,
                reason: "ELF machine 183 (aarch64), expected 62 (x86_64)".into(),
            }],
            ..Default::default()
        };
        let check = check_native_runtime_tools(&host);
        assert!(!check.ok);
        assert!(
            check.detail.contains("opus development files"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("dav1d development files"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("PKG_CONFIG=/missing/pkg-config"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("search path: /explicit/pkgconfig"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("ELF machine 183"), "{}", check.detail);
    }

    #[test]
    fn auto_jobs_caps_by_budget_and_never_returns_zero() {
        assert_eq!(auto_jobs(Some(2 * 1024 * 1024 * 1024)), 1);
        assert!(auto_jobs(Some(0)) >= 1);
        assert!(auto_jobs(None) >= 1);
        assert!(auto_jobs(Some(1024 * 1024 * 1024 * 1024)) <= 32);
    }
}
