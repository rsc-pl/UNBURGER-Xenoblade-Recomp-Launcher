// SPDX-License-Identifier: GPL-3.0-or-later
//! Managed native Python venv for the upstream setup engine.
//!
//! The v0.3.6 release package ships a Windows embedded interpreter at
//! `<payload>/tools/python/python.exe`. Upstream `resolve_python()` returned that file first, so a
//! native Linux run tried to execute a PE and the doctor died with `Permission denied` before it
//! could inspect the dump. The launcher must not rely on that interpreter:
//!
//! * it creates one venv at `<install>/work/python-venv` with the host `python3`;
//! * it installs `capstone`, `lz4`, `zstandard`, `pillow` and `numpy` there (no `sudo`, no
//!   `--break-system-packages`, no system site-packages);
//! * it exposes the **pure-Python** `nxrecomp` package that travels inside the payload through a
//!   `.pth` file; `nxrecomp` is not a PyPI dependency and is never downloaded blindly;
//! * it exposes the package's sibling `games/` directory too: `nxrecomp.config.load_game()` resolves
//!   `<nxrecomp package parent>/games/<name>/config.py`, so linking the package alone leaves
//!   `games/xc2ns2/config.py` missing and the lifter dies with `FileNotFoundError`;
//! * it validates `import capstone, lz4.block, zstandard, nxrecomp, PIL, numpy` before the doctor
//!   proceeds.
//!
//! The resolved interpreter (the managed venv or a verified payload interpreter used in place) is
//! exported as `XC2_PYTHON` to package-mode engine invocations and as the title-specific
//! `XC1_PYTHON`, `XC2_PYTHON`, `XC3_PYTHON` or `XCX_PYTHON` variable to each native build script.
//! The stacked `python-resolve.patch` makes the upstream script prefer it and never execute the
//! bundled PE on Linux. Checkout mode keeps the host interpreter (it has no bundled PE).
//!
//! `cargo test` never runs pip: [`command_plan`] is a pure argv/path builder, and the orchestrator
//! only calls [`ensure_venv`] when `SetupRunOptions::managed_venv` is true (production default,
//! disabled by hermetic tests).

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::native_link::{is_elf, AdapterCommand, CommandRunner};
use super::CancelToken;

/// Directory below the install root. Everything this module writes stays inside it.
pub const VENV_RELATIVE_DIR: &str = "work/python-venv";

/// Subdirectory of the venv that holds the `nxrecomp` and `games` symlinks.
pub const NXRECOMP_LINK_DIR: &str = "nxrecomp-path";

/// Sibling directory of the `nxrecomp` package that `nxrecomp.config.load_game()` loads from.
///
/// `load_game()` computes `here = dirname(dirname(abspath(nxrecomp/config.py)))` and reads
/// `here/games/<name>/config.py` (`nxrecomp/config.py:52-61`). Since Python reports the path it
/// imported through (not the symlink target), the venv link directory must contain a `games`
/// sibling, not just a `nxrecomp` link.
pub const NXRECOMP_GAMES_DIR: &str = "games";

/// `site-packages` file that adds the [NXRECOMP_LINK_DIR] path on every interpreter start.
pub const NXRECOMP_PTH: &str = "xc2_nxrecomp.pth";

/// The relocatable interpreter path an upstream Linux release package carries.
pub const PAYLOAD_PYTHON_RELATIVE: &str = "tools/python/bin/python3";

/// Directory below the payload root that holds the bundled interpreter and its licence.
pub const PAYLOAD_PYTHON_DIR: &str = "tools/python";

/// The PSF licence text that belongs to the bundled interpreter.
pub const PAYLOAD_LICENSE_RELATIVE: &str = "tools/python/LICENSE.txt";

/// The payload notice that records the bundled tools and their licences.
pub const PAYLOAD_BUNDLED_TOOLS_RELATIVE: &str = "licenses/BUNDLED_TOOLS.txt";

/// The GLIBC baseline this launcher supports for a bundled payload interpreter.
pub const PAYLOAD_GLIBC_CEILING: &str = "2.35";

/// Directory name of the launcher-bundled portable Python payload.
pub const MANAGED_PAYLOAD_DIR: &str = "python-payload";

/// Deterministic manifest inside the managed Python payload.
pub const MANAGED_PAYLOAD_MANIFEST: &str = "manifest.json";

/// The pinned portable CPython release and ABI inside the managed payload.
pub const MANAGED_PAYLOAD_VERSION: &str = "3.13.18";
pub const MANAGED_PAYLOAD_ABI: &str = "cpython-313-x86_64-linux-gnu";

/// SHA-256 of the pinned `manifest.json` inside the managed Python payload. The manifest
/// records every payload file and its SHA-256; pinning the manifest identity here keeps a
/// substituted payload from passing integrity checks.
pub const MANAGED_PAYLOAD_MANIFEST_SHA256: &str =
    "515323c0b0f108a10be65955a024b3ab7629f1e362b81925c2602d161861ee27";

/// Marker in a managed venv recording which interpreter and packages produced it.
pub const VENV_SOURCE_MARKER: &str = ".xc2-python-source.json";

/// Exact PyPI distributions installed into a new managed venv. `nxrecomp` is deliberately absent:
/// it is source that ships with the payload, not a published wheel.
///
/// The versions are pinned because pip otherwise selects the newest release on every run and may
/// fall back to an sdist for a new CPython ABI. These releases publish binary wheels for CPython
/// 3.11 through 3.14: capstone is a `py3` wheel, lz4 4.4.5 and zstandard 0.25.0 have
/// cp311..cp314 wheels, Pillow 12.3.0 has cp311..cp315 wheels and NumPy 2.3.5 has cp311..cp314
/// wheels.
pub const PIP_PACKAGES: &[&str] = &[
    "capstone==5.0.9",
    "lz4==4.4.5",
    "zstandard==0.25.0",
    "pillow==12.3.0",
    "numpy==2.3.5",
];

/// CPython minor versions with a validated binary-wheel set for [`PIP_PACKAGES`].
pub const SUPPORTED_PYTHON_MINORS: &[u32] = &[11, 12, 13, 14];

/// Modules the doctor, lift steps and PBR Workbench must be able to import from the managed
/// payload.
pub const REQUIRED_IMPORTS: &[&str] = &[
    "capstone",
    "lz4.block",
    "zstandard",
    "nxrecomp",
    "PIL",
    "numpy",
];

/// The import expression used by the validation command and by the upstream package doctor.
pub const IMPORT_SNIPPET: &str = "import capstone, lz4.block, zstandard, nxrecomp, PIL, numpy";

/// Modules an upstream Linux payload must provide. The upstream v0.4.0 payload predates the
/// PBR Workbench dependencies, so its interpreter is validated with this narrower list.
const UPSTREAM_PAYLOAD_IMPORT_SNIPPET: &str = "import capstone, lz4.block, zstandard, nxrecomp";

/// A JSON probe that identifies the interpreter and whether this ABI can use the pinned wheels.
pub const PYTHON_PROBE_SNIPPET: &str = r#"import json, platform, sys, sysconfig, importlib.util
print(json.dumps({
  "implementation": sys.implementation.name,
  "major": sys.version_info.major,
  "minor": sys.version_info.minor,
  "patch": sys.version_info.micro,
  "machine": platform.machine(),
  "bits": 64 if sys.maxsize > 2**32 else 32,
  "venv": importlib.util.find_spec("venv") is not None and importlib.util.find_spec("ensurepip") is not None,
  "include": sysconfig.get_path("include") or "",
  "soabi": sysconfig.get_config_var("SOABI") or "",
}))"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenvLayout {
    pub root: PathBuf,
    pub python: PathBuf,
}

impl VenvLayout {
    /// `<install>/work/python-venv` with the interpreter path for the current host.
    pub fn for_install(install_root: &Path) -> Self {
        let root = install_root.join(VENV_RELATIVE_DIR);
        let python = if cfg!(windows) {
            root.join("Scripts").join("python.exe")
        } else {
            root.join("bin").join("python")
        };
        Self { root, python }
    }

    pub fn is_present(&self) -> bool {
        self.python.is_file()
    }

    pub fn is_native(&self) -> bool {
        self.python.is_file() && is_elf(&self.python)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenvCommandPlan {
    pub create: AdapterCommand,
    pub install: AdapterCommand,
    pub validate: AdapterCommand,
}

fn command(program: PathBuf, args: Vec<String>, cwd: PathBuf) -> AdapterCommand {
    let mut env = crate::setup::host_env::HostEnvironment::build_env_pairs();
    env.push(("PYTHONNOUSERSITE".to_string(), "1".to_string()));
    env.push(("PYTHONHOME".to_string(), String::new()));
    env.push(("PYTHONPATH".to_string(), String::new()));
    env.push(("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()));
    env.push(("PIP_DISABLE_PIP_VERSION_CHECK".to_string(), "1".to_string()));
    AdapterCommand {
        program,
        args,
        cwd,
        env,
    }
}

/// A read-only import validation command for a bundled payload interpreter. `-B` prevents the
/// interpreter from writing bytecode beside a writable payload even though `-E` ignores the
/// environment.
fn payload_validate_command(layout: &VenvLayout, python: &Path, snippet: &str) -> AdapterCommand {
    command(
        python.to_path_buf(),
        vec![
            "-E".into(),
            "-s".into(),
            "-B".into(),
            "-c".into(),
            snippet.into(),
        ],
        layout.root.clone(),
    )
}

fn install_root_of(layout: &VenvLayout) -> PathBuf {
    layout
        .root
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| layout.root.clone())
}

/// Pure argv/path builder. No process starts here, so a unit test can assert the exact command
/// without network, pip, a venv or the host filesystem.
pub fn command_plan(layout: &VenvLayout, host_python: &Path) -> VenvCommandPlan {
    let install_root = install_root_of(layout);
    let create = command(
        host_python.to_path_buf(),
        vec![
            "-E".into(),
            "-s".into(),
            "-m".into(),
            "venv".into(),
            "--clear".into(),
            layout.root.to_string_lossy().into_owned(),
        ],
        install_root,
    );
    let mut install_args = vec![
        "-E".into(),
        "-s".into(),
        "-m".into(),
        "pip".into(),
        "install".into(),
        "--disable-pip-version-check".into(),
        "--no-input".into(),
        "--no-deps".into(),
        "--only-binary=:all:".into(),
    ];
    install_args.extend(PIP_PACKAGES.iter().map(|name| (*name).to_string()));
    let install = command(layout.python.clone(), install_args, layout.root.clone());
    let validate = command(
        layout.python.clone(),
        vec!["-E".into(), "-s".into(), "-c".into(), IMPORT_SNIPPET.into()],
        layout.root.clone(),
    );
    VenvCommandPlan {
        create,
        install,
        validate,
    }
}

/// `<venv>/lib/pythonX.Y/site-packages`, discovered without running Python.
pub fn site_packages(layout: &VenvLayout) -> Option<PathBuf> {
    if cfg!(windows) {
        let candidate = layout.root.join("Lib").join("site-packages");
        return candidate.is_dir().then_some(candidate);
    }
    let lib = layout.root.join("lib");
    let mut versions: Vec<PathBuf> = fs::read_dir(&lib)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("python"))
        })
        .collect();
    versions.sort();
    versions
        .into_iter()
        .map(|version| version.join("site-packages"))
        .find(|candidate| candidate.is_dir())
}

/// The pure-Python `nxrecomp` source that travels with the package. Never PyPI.
pub fn nxrecomp_source(payload_root: &Path) -> Option<PathBuf> {
    let mut candidates = vec![
        payload_root
            .join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("nxrecomp"),
        payload_root
            .join("third_party")
            .join("nxrecomp")
            .join("recomp")
            .join("nxrecomp"),
    ];
    if let Ok(entries) = fs::read_dir(payload_root.join("tools").join("python").join("lib")) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("python"))
            })
            .collect();
        versions.sort();
        for version in versions {
            candidates.push(version.join("site-packages").join("nxrecomp"));
        }
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.is_dir() && candidate.join("__init__.py").is_file())
}

/// Create the venv links that expose the payload's pure-Python lifter, plus the `.pth` that adds
/// their parent directory to `sys.path`.
///
/// Two links are required because `nxrecomp.config.load_game()` resolves the game config relative
/// to the imported package path:
///
/// * `nxrecomp-path/nxrecomp` -> `<payload>/.../site-packages/nxrecomp`;
/// * `nxrecomp-path/games` -> `<payload>/.../site-packages/games`, the sibling that
///   `load_game('xc2ns2')` reads as `nxrecomp-path/games/xc2ns2/config.py`.
///
/// Without the second link the doctor still imports `nxrecomp` (the import check only names the
/// package), and the lift then dies with
/// `FileNotFoundError: .../nxrecomp-path/games/xc2ns2/config.py`. Idempotent: an existing link/pth
/// is replaced so a payload update or a moved install cannot leave a dangling path behind.
pub fn configure_nxrecomp(
    layout: &VenvLayout,
    payload_root: &Path,
) -> Result<Option<PathBuf>, VenvError> {
    let link_dir = layout.root.join(NXRECOMP_LINK_DIR);
    let site =
        site_packages(layout).ok_or_else(|| VenvError::MissingSitePackages(layout.root.clone()))?;
    let pth = site.join(NXRECOMP_PTH);
    let Some(source) = nxrecomp_source(payload_root) else {
        let _ = fs::remove_file(&pth);
        return Ok(None);
    };
    let source_root = source.parent().ok_or_else(|| {
        VenvError::Io(format!(
            "the nxrecomp source {} has no parent directory",
            source.display()
        ))
    })?;
    let games = source_root.join(NXRECOMP_GAMES_DIR);
    if !games.is_dir() {
        return Err(VenvError::MissingGameConfig(games));
    }

    fs::create_dir_all(&link_dir).map_err(|error| {
        VenvError::Io(format!("could not create {}: {error}", link_dir.display()))
    })?;
    replace_symlink(&link_dir.join("nxrecomp"), &source)?;
    replace_symlink(&link_dir.join(NXRECOMP_GAMES_DIR), &games)?;

    let mut text = link_dir.to_string_lossy().into_owned();
    text.push('\n');
    fs::write(&pth, text)
        .map_err(|error| VenvError::Io(format!("could not write {}: {error}", pth.display())))?;
    Ok(Some(source))
}

/// Point `link` at `source`, replacing a stale file, directory or symlink.
#[cfg(not(windows))]
fn replace_symlink(link: &Path, source: &Path) -> Result<(), VenvError> {
    match fs::symlink_metadata(link) {
        Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_file() => {
            fs::remove_file(link).map_err(|error| {
                VenvError::Io(format!("could not replace {}: {error}", link.display()))
            })?;
        }
        Ok(_) => {
            fs::remove_dir_all(link).map_err(|error| {
                VenvError::Io(format!("could not replace {}: {error}", link.display()))
            })?;
        }
        Err(_) => {}
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(source, link).map_err(|error| {
        VenvError::Io(format!(
            "could not link {} -> {}: {error}",
            link.display(),
            source.display()
        ))
    })?;
    #[cfg(not(unix))]
    {
        let _ = (link, source);
        return Err(VenvError::Io(
            "the managed venv nxrecomp links need Unix symlinks".into(),
        ));
    }
    Ok(())
}

/// Windows uses a directory junction so the managed link works without symlink privilege,
/// falling back to a staged copy when the filesystem does not support junctions (e.g. exFAT).
#[cfg(windows)]
fn replace_symlink(link: &Path, source: &Path) -> Result<(), VenvError> {
    if let Ok(crate::platform::fs::PathEntryKind::Directory) =
        crate::platform::fs::inspect_path_entry(link)
    {
        fs::remove_dir_all(link)
            .map_err(|error| VenvError::Io(format!("could not replace {}: {error}", link.display())))?;
    }
    crate::platform::fs::link_dir_or_copy(source, link).map_err(|error| {
        VenvError::Io(format!(
            "could not link {} -> {}: {error}",
            link.display(),
            source.display()
        ))
    })?;
    Ok(())
}

/// The facts a candidate interpreter reports before it is allowed to provision the venv.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonInfo {
    pub implementation: String,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub machine: String,
    pub bits: u32,
    pub venv_available: bool,
    pub include_dir: Option<PathBuf>,
    pub headers_present: bool,
    pub soabi: String,
}

impl PythonInfo {
    pub fn version_label(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }

    pub fn full_version_label(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }

    pub fn parse(stdout: &str) -> Result<Self, String> {
        let line = stdout
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| line.starts_with('{'))
            .ok_or_else(|| {
                "the interpreter did not print its version/ABI probe result".to_string()
            })?;
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("the interpreter probe is not valid JSON: {error}"))?;
        let implementation = value
            .get("implementation")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let major = value
            .get("major")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "the interpreter probe has no major version".to_string())?
            as u32;
        let minor = value
            .get("minor")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "the interpreter probe has no minor version".to_string())?
            as u32;
        let patch = value
            .get("patch")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as u32;
        let machine = value
            .get("machine")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let bits = value
            .get("bits")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as u32;
        let venv_available = value
            .get("venv")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let include = value
            .get("include")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let include_dir = (!include.is_empty()).then(|| PathBuf::from(include));
        let headers_present = include_dir
            .as_ref()
            .is_some_and(|dir| dir.join("Python.h").is_file());
        let soabi = value
            .get("soabi")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(Self {
            implementation,
            major,
            minor,
            patch,
            machine,
            bits,
            venv_available,
            include_dir,
            headers_present,
            soabi,
        })
    }

    fn header_note(&self) -> String {
        let include = self
            .include_dir
            .as_ref()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| "the interpreter include directory".to_string());
        if self.headers_present {
            format!(
                "matching Python headers were found at {include}/Python.h, but this launcher does not build the pinned dependencies from source for an ABI without validated wheels"
            )
        } else {
            format!(
                "a source build would also need Python.h, which is missing at {include}/Python.h; install the matching development headers or select a supported CPython interpreter"
            )
        }
    }

    fn include_note(&self) -> String {
        self.include_dir
            .as_ref()
            .map(|dir| dir.join("Python.h").display().to_string())
            .unwrap_or_else(|| "Python.h".to_string())
    }
}

fn normalize_machine(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "amd64" => "x86_64".to_string(),
        "arm64" => "aarch64".to_string(),
        other => other.to_string(),
    }
}

fn host_machine() -> String {
    normalize_machine(std::env::consts::ARCH)
}

/// Return the exact pinned wheel set for this interpreter, or the reason it is not supported.
pub fn evaluate_python(info: &PythonInfo) -> Result<Vec<&'static str>, String> {
    evaluate_python_with(info, true)
}

/// Validate a bundled payload interpreter against the same CPython ABI matrix. A payload
/// interpreter already carries its own site-packages, so it does not need the host venv module.
pub fn evaluate_payload_python(info: &PythonInfo) -> Result<Vec<&'static str>, String> {
    evaluate_python_with(info, false)
}

fn evaluate_python_with(
    info: &PythonInfo,
    require_venv: bool,
) -> Result<Vec<&'static str>, String> {
    if info.implementation != "cpython" {
        return Err(format!(
            "{} is not CPython; only CPython 3.11 through 3.14 has the validated wheel set",
            if info.implementation.is_empty() {
                "the interpreter"
            } else {
                info.implementation.as_str()
            }
        ));
    }
    if info.bits != 64 {
        return Err(format!(
            "CPython uses {}-bit pointers; the managed runtime requires 64-bit Linux",
            info.bits
        ));
    }
    let expected = host_machine();
    let actual = normalize_machine(&info.machine);
    if !actual.is_empty() && actual != expected {
        return Err(format!(
            "interpreter machine {actual} differs from the host machine {expected}"
        ));
    }
    let abi_prefix = format!("cpython-{}{}", info.major, info.minor);
    if !info.soabi.starts_with(&abi_prefix) {
        let reported = if info.soabi.is_empty() {
            "<none>"
        } else {
            info.soabi.as_str()
        };
        return Err(format!(
            "interpreter ABI {reported} does not match CPython {}.{} (expected a {abi_prefix} SOABI)",
            info.major, info.minor
        ));
    }
    if info.major != 3 {
        return Err(format!(
            "Python {}.{} is not supported; CPython 3.11 through 3.14 is required",
            info.major, info.minor
        ));
    }
    if !SUPPORTED_PYTHON_MINORS.contains(&info.minor) {
        let reason = if info.minor < 11 {
            format!(
                "CPython 3.{} is older than the supported CPython 3.11 through 3.14 wheel matrix",
                info.minor
            )
        } else if info.minor == 15 {
            format!(
                "CPython 3.15 has no validated binary wheel set: lz4 4.4.5 and numpy 2.3.5 publish no cp315 wheel (capstone 5.0.9 is a py3 wheel and zstandard 0.26.0 has cp315, while the pinned zstandard 0.25.0 stops at cp314); {}",
                info.header_note()
            )
        } else {
            format!(
                "CPython 3.{} is newer than the validated binary wheel matrix (CPython 3.11 through 3.14); {}",
                info.minor,
                info.header_note()
            )
        };
        return Err(reason);
    }
    if require_venv && !info.venv_available {
        return Err(format!(
            "CPython 3.{} lacks the venv/ensurepip modules; install the distribution's python3-venv package or select another supported interpreter",
            info.minor
        ));
    }
    Ok(PIP_PACKAGES.to_vec())
}

/// A verified interpreter that travels inside an upstream release payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadPython {
    pub root: PathBuf,
    pub python: PathBuf,
    pub info: PythonInfo,
    pub license: PathBuf,
    pub max_glibc: Option<String>,
}

/// The bundled Linux interpreter path below a payload root, when the payload carries one.
pub fn payload_python_candidate(payload_root: &Path) -> Option<PathBuf> {
    let candidate = payload_root.join(PAYLOAD_PYTHON_RELATIVE);
    candidate.is_file().then_some(candidate)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn same_path(left: &Path, right: &Path) -> bool {
    canonical_or_original(left) == canonical_or_original(right)
}

fn compare_version(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |value: &str| -> Vec<u64> {
        value
            .split('.')
            .filter_map(|part| part.parse::<u64>().ok())
            .collect()
    };
    parse(left).cmp(&parse(right))
}

struct ElfSection {
    name: String,
    kind: u32,
    offset: u64,
    size: u64,
    link: u32,
}

fn read_file_range(file: &mut fs::File, offset: u64, size: u64) -> Result<Vec<u8>, String> {
    if size > 16 * 1024 * 1024 {
        return Err(format!("ELF section size {size} is unusually large"));
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|error| format!("could not seek to ELF offset {offset}: {error}"))?;
    let mut buffer = vec![0u8; size as usize];
    file.read_exact(&mut buffer)
        .map_err(|error| format!("could not read ELF section at {offset}: {error}"))?;
    Ok(buffer)
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn c_string(table: &[u8], offset: usize) -> Option<String> {
    let tail = table.get(offset..)?;
    let end = tail.iter().position(|byte| *byte == 0)?;
    String::from_utf8(tail[..end].to_vec()).ok()
}

fn elf_sections(file: &mut fs::File) -> Result<Vec<ElfSection>, String> {
    let total = file
        .metadata()
        .map_err(|error| format!("could not read ELF metadata: {error}"))?
        .len();
    if total < 64 {
        return Ok(Vec::new());
    }
    let header = read_file_range(file, 0, 64)?;
    if header.get(..4) != Some(b"\x7fELF") {
        return Err("missing ELF magic".into());
    }
    if header.get(4) != Some(&2) || header.get(5) != Some(&1) {
        return Err("expected a 64-bit little-endian ELF".into());
    }
    let shoff = u64_at(&header, 0x28).unwrap_or(0);
    let shentsize = u16_at(&header, 0x3A).unwrap_or(0) as u64;
    let shnum = u16_at(&header, 0x3C).unwrap_or(0) as u64;
    let shstrndx = u16_at(&header, 0x3E).unwrap_or(0) as usize;
    if shoff == 0 || shnum == 0 {
        return Ok(Vec::new());
    }
    if shentsize < 64 || shnum > 100_000 {
        return Err("invalid ELF section table".into());
    }
    let table_end = shoff
        .checked_add(shnum.saturating_mul(shentsize))
        .ok_or_else(|| "ELF section table overflows".to_string())?;
    if table_end > total {
        return Err("ELF section table extends past the end of the file".into());
    }
    let mut raw = Vec::with_capacity(shnum as usize * 64);
    for index in 0..shnum {
        let offset = shoff + index * shentsize;
        raw.push(read_file_range(file, offset, 64)?);
    }
    let shstr_section = raw
        .get(shstrndx)
        .ok_or_else(|| "ELF section name table is missing".to_string())?;
    let shstr_offset =
        u64_at(shstr_section, 0x18).ok_or_else(|| "bad section name table".to_string())?;
    let shstr_size =
        u64_at(shstr_section, 0x20).ok_or_else(|| "bad section name table".to_string())?;
    let shstr = read_file_range(file, shstr_offset, shstr_size)?;
    let mut sections = Vec::with_capacity(shnum as usize);
    for entry in raw {
        let name_offset = u32_at(&entry, 0).unwrap_or(0) as usize;
        let name = c_string(&shstr, name_offset).unwrap_or_default();
        sections.push(ElfSection {
            name,
            kind: u32_at(&entry, 4).unwrap_or(0),
            offset: u64_at(&entry, 0x18).unwrap_or(0),
            size: u64_at(&entry, 0x20).unwrap_or(0),
            link: u32_at(&entry, 0x28).unwrap_or(0),
        });
    }
    Ok(sections)
}

/// Highest `GLIBC_<version>` symbol version an ELF file requires, read without spawning
/// `readelf`. `Ok(None)` means the file has no version-requirement section.
pub fn elf_glibc_requirement(path: &Path) -> Result<Option<String>, String> {
    let mut file = fs::File::open(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let sections = elf_sections(&mut file)?;
    let Some(version_section) = sections
        .iter()
        .find(|section| section.kind == 0x6fff_fffe || section.name == ".gnu.version_r")
    else {
        return Ok(None);
    };
    let Some(dynstr_section) = sections.get(version_section.link as usize) else {
        return Err("version-requirement section has no string table".into());
    };
    let dynstr = read_file_range(&mut file, dynstr_section.offset, dynstr_section.size)?;
    let data = read_file_range(&mut file, version_section.offset, version_section.size)?;
    let mut max: Option<String> = None;
    let mut offset = 0usize;
    while offset + 16 <= data.len() {
        let count = u16_at(&data, offset + 2).unwrap_or(0) as usize;
        let aux = u32_at(&data, offset + 8).unwrap_or(0) as usize;
        let next = u32_at(&data, offset + 12).unwrap_or(0) as usize;
        let mut aux_offset = offset.saturating_add(aux);
        for _ in 0..count {
            if aux_offset + 16 > data.len() {
                break;
            }
            let name_offset = u32_at(&data, aux_offset + 8).unwrap_or(0) as usize;
            let aux_next = u32_at(&data, aux_offset + 12).unwrap_or(0) as usize;
            if let Some(name) = c_string(&dynstr, name_offset) {
                if let Some(version) = name.strip_prefix("GLIBC_") {
                    let replace = max
                        .as_deref()
                        .is_none_or(|current| compare_version(version, current).is_gt());
                    if replace {
                        max = Some(version.to_string());
                    }
                }
            }
            if aux_next == 0 {
                break;
            }
            aux_offset = aux_offset.saturating_add(aux_next);
        }
        if next == 0 {
            break;
        }
        offset = offset.saturating_add(next);
    }
    Ok(max)
}

fn collect_payload_elfs(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 5 || out.len() >= 4096 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= 4096 {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_payload_elfs(&path, out, depth + 1);
        } else if meta.is_file() && is_elf(&path) {
            out.push(path);
        }
    }
}

fn payload_glibc_requirement(
    payload_root: &Path,
    python: &Path,
) -> Result<Option<String>, VenvError> {
    let root = payload_root.join(PAYLOAD_PYTHON_DIR);
    let mut files = vec![python.to_path_buf()];
    collect_payload_elfs(&root.join("lib"), &mut files, 0);
    let mut max: Option<String> = None;
    for path in files {
        let required =
            elf_glibc_requirement(&path).map_err(|reason| VenvError::PayloadInvalid {
                path: path.clone(),
                reason,
            })?;
        if let Some(version) = required {
            let replace = max
                .as_deref()
                .is_none_or(|current| compare_version(&version, current).is_gt());
            if replace {
                max = Some(version);
            }
        }
    }
    Ok(max)
}

fn payload_license_problem(payload_root: &Path) -> Option<VenvError> {
    let license = payload_root.join(PAYLOAD_LICENSE_RELATIVE);
    let Ok(text) = fs::read_to_string(&license) else {
        return Some(VenvError::PayloadLicenseMissing(license));
    };
    if text.trim().is_empty() || !text.contains("Python Software Foundation") {
        return Some(VenvError::PayloadLicenseMissing(license));
    }
    let bundled = payload_root.join(PAYLOAD_BUNDLED_TOOLS_RELATIVE);
    let Ok(notice) = fs::read_to_string(&bundled) else {
        return Some(VenvError::PayloadLicenseMissing(bundled));
    };
    if !notice.contains("tools/python")
        || !notice.contains("capstone")
        || !notice.contains("lz4")
        || !notice.contains("zstandard")
    {
        return Some(VenvError::PayloadInvalid {
            path: bundled,
            reason:
                "the bundled-tools notice does not name tools/python, capstone, lz4 and zstandard"
                    .into(),
        });
    }
    None
}

/// Validate the bundled interpreter an upstream Linux payload carries. The caller must already
/// have verified the payload root (`bootstrap::payload_identity`). Returns `Ok(None)` when the
/// payload carries no Linux interpreter, as the Windows package does on a Linux host.
pub fn verify_payload_python(
    runner: &dyn CommandRunner,
    payload_root: &Path,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<Option<PayloadPython>, VenvError> {
    let Some(python) = payload_python_candidate(payload_root) else {
        return Ok(None);
    };
    if !payload_root.join("engine").join("xc2_setup.py").is_file() {
        return Err(VenvError::PayloadInvalid {
            path: payload_root.to_path_buf(),
            reason: "no engine/xc2_setup.py marks the verified upstream payload root".into(),
        });
    }
    let root_canonical = canonical_or_original(payload_root);
    let python_canonical = canonical_or_original(&python);
    let expected_root = root_canonical.join(PAYLOAD_PYTHON_DIR);
    if !python_canonical.starts_with(&expected_root) {
        return Err(VenvError::PayloadInvalid {
            path: python,
            reason: format!(
                "the interpreter resolves to {}, outside the payload directory {}",
                python_canonical.display(),
                expected_root.display()
            ),
        });
    }
    if let Some(error) = payload_license_problem(payload_root) {
        return Err(error);
    }
    if let Err(reason) = crate::setup::host_env::host_elf_problem(&python) {
        return Err(VenvError::PayloadInvalid {
            path: python,
            reason: format!("the bundled interpreter is not a native host ELF: {reason}"),
        });
    }
    let max_glibc = payload_glibc_requirement(payload_root, &python)?;
    if let Some(required) = &max_glibc {
        if compare_version(required, PAYLOAD_GLIBC_CEILING).is_gt() {
            return Err(VenvError::PayloadGlibcTooNew {
                path: python,
                required: required.clone(),
                ceiling: PAYLOAD_GLIBC_CEILING,
            });
        }
    }
    let info = probe_python(runner, &python, payload_root, cancel, log)?;
    evaluate_payload_python(&info).map_err(|reason| VenvError::UnsupportedInterpreter {
        path: python.clone(),
        version: info.version_label(),
        reason: format!("the bundled payload interpreter is unsupported: {reason}"),
    })?;
    let layout = VenvLayout {
        root: payload_root.join(PAYLOAD_PYTHON_DIR),
        python: python.clone(),
    };
    let validate = payload_validate_command(&layout, &python, UPSTREAM_PAYLOAD_IMPORT_SNIPPET);
    let output = run_output(runner, &validate, cancel, log)?;
    if output.status != 0 {
        return Err(VenvError::PayloadImportsFailed {
            path: python,
            detail: format!(
                "the import check exited with status {}{}",
                output.status,
                output_detail(&output)
            ),
        });
    }
    let license = payload_root.join(PAYLOAD_LICENSE_RELATIVE);
    let _ = writeln!(
        log,
        "python: verified upstream payload interpreter {} (CPython {}; SOABI {}; max GLIBC {}; license {}); reusing it offline without a venv or pip",
        python.display(),
        info.version_label(),
        info.soabi,
        max_glibc.as_deref().unwrap_or("none"),
        license.display()
    );
    Ok(Some(PayloadPython {
        root: layout.root,
        python,
        info,
        license,
        max_glibc,
    }))
}

/// Launcher-relative locations of the managed Python payload. An explicit configured path is
/// authoritative; otherwise the payload is looked up beside the launcher resources
/// (`<exe_dir>/../share/<launcher>/python-payload`), under the current and legacy launcher names.
/// The launcher uses the bundled payload in place and never copies or downloads it into a second
/// cache directory.
pub fn managed_payload_roots(configured: Option<&Path>, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    if let Some(path) = configured.filter(|path| !path.as_os_str().is_empty()) {
        return vec![path.to_path_buf()];
    }
    let mut roots = Vec::new();
    if let Some(exe_dir) = exe_dir {
        for share in ["xenoblade-launcher", "xc2-launcher"] {
            roots.push(
                exe_dir
                    .join("..")
                    .join("share")
                    .join(share)
                    .join(MANAGED_PAYLOAD_DIR),
            );
        }
    }
    roots
}

/// The interpreter path inside a managed Python payload root.
pub fn managed_payload_python_path(root: &Path) -> PathBuf {
    root.join(PAYLOAD_PYTHON_RELATIVE)
}

/// Find the first present managed Python payload interpreter. This is the read-only selection
/// used by the GUI services and the Setup doctor; full manifest verification happens in
/// [`verify_managed_python_payload`] before Setup uses the interpreter.
pub fn find_managed_python_payload(
    configured: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Option<PathBuf> {
    for root in managed_payload_roots(configured, exe_dir) {
        let manifest = root.join(MANAGED_PAYLOAD_MANIFEST);
        let python = managed_payload_python_path(&root);
        if manifest.is_file() && python.is_file() && is_elf(&python) {
            return Some(python);
        }
    }
    None
}

/// Find the launcher-bundled managed Python interpreter next to the current executable.
pub fn bundled_managed_python() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    find_managed_python_payload(None, exe_dir.as_deref())
}

#[derive(Clone, Debug, serde::Deserialize)]
struct ManagedPayloadFile {
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct ManagedPayloadPython {
    implementation: String,
    version: String,
    major: u32,
    minor: u32,
    patch: u32,
    executable: String,
    license: String,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct ManagedPayloadDependency {
    name: String,
    version: String,
    wheel: String,
    wheel_sha256: String,
    license_file: String,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct ManagedPayloadManifest {
    schema: u32,
    kind: String,
    version: String,
    platform: String,
    machine: String,
    bits: u32,
    abi: String,
    glibc_ceiling: String,
    #[serde(default)]
    elf_glibc_max: Option<String>,
    python: ManagedPayloadPython,
    dependencies: Vec<ManagedPayloadDependency>,
    required_imports: Vec<String>,
    licenses: Vec<String>,
    files: Vec<ManagedPayloadFile>,
    file_count: usize,
    total_bytes: u64,
}

fn sha256_of_file(path: &Path) -> Result<String, VenvError> {
    let mut file = fs::File::open(path)
        .map_err(|error| VenvError::Io(format!("could not open {}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            VenvError::Io(format!("could not read {}: {error}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn is_safe_payload_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn satisfy_manifest_pins(manifest: &ManagedPayloadManifest) -> Result<(), String> {
    let expected_packages: Vec<(&str, &str)> = PIP_PACKAGES
        .iter()
        .map(|package| package.split_once("==").unwrap_or((package, "")))
        .collect();
    if manifest.dependencies.len() != expected_packages.len() {
        return Err(format!(
            "the dependency pin list has {} entries; expected {}",
            manifest.dependencies.len(),
            expected_packages.len()
        ));
    }
    for (name, version) in &expected_packages {
        let found = manifest
            .dependencies
            .iter()
            .find(|dependency| dependency.name == *name)
            .ok_or_else(|| format!("the dependency pin {name}=={version} is missing"))?;
        if found.version != *version {
            return Err(format!(
                "the dependency {name} is pinned to {} instead of {version}",
                found.version
            ));
        }
        if found.wheel.is_empty() || found.wheel_sha256.len() != 64 || found.license_file.is_empty()
        {
            return Err(format!("the dependency {name} record is incomplete"));
        }
    }
    if manifest.required_imports != REQUIRED_IMPORTS {
        return Err("the payload import list does not match the required imports".into());
    }
    Ok(())
}

/// Validate a launcher-bundled portable Python payload. Returns `Ok(None)` when the payload root
/// is not present; an existing but incomplete or altered tree fails closed with a payload error.
pub fn verify_managed_python_payload(
    runner: &dyn CommandRunner,
    payload_root: &Path,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<Option<PayloadPython>, VenvError> {
    verify_managed_python_payload_with(
        runner,
        payload_root,
        cancel,
        log,
        MANAGED_PAYLOAD_MANIFEST_SHA256,
    )
}

fn verify_managed_python_payload_with(
    runner: &dyn CommandRunner,
    payload_root: &Path,
    cancel: &CancelToken,
    log: &mut dyn Write,
    expected_manifest_sha256: &str,
) -> Result<Option<PayloadPython>, VenvError> {
    if !payload_root.exists() {
        return Ok(None);
    }
    if !payload_root.is_dir() {
        return Err(VenvError::PayloadInvalid {
            path: payload_root.to_path_buf(),
            reason: "the managed Python payload path is not a directory".into(),
        });
    }
    let manifest_path = payload_root.join(MANAGED_PAYLOAD_MANIFEST);
    if !manifest_path.is_file() {
        return Err(VenvError::PayloadMissing(manifest_path));
    }
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| VenvError::PayloadInvalid {
        path: manifest_path.clone(),
        reason: format!("the manifest could not be read: {error}"),
    })?;
    let manifest_digest = {
        let mut hasher = Sha256::new();
        hasher.update(&manifest_bytes);
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    if !manifest_digest.eq_ignore_ascii_case(expected_manifest_sha256) {
        return Err(VenvError::PayloadInvalid {
            path: manifest_path,
            reason: format!(
                "the manifest SHA-256 {manifest_digest} is not the pinned managed Python payload identity {expected_manifest_sha256}"
            ),
        });
    }
    let manifest: ManagedPayloadManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|error| VenvError::PayloadInvalid {
            path: payload_root.join(MANAGED_PAYLOAD_MANIFEST),
            reason: format!("the payload manifest is invalid JSON: {error}"),
        })?;
    let invalid = |reason: String| VenvError::PayloadInvalid {
        path: payload_root.to_path_buf(),
        reason,
    };
    if manifest.schema != 1 || manifest.kind != "managed-python-payload" {
        return Err(invalid(
            "the manifest schema or kind is not a managed Python payload".into(),
        ));
    }
    if manifest.version != MANAGED_PAYLOAD_VERSION
        || manifest.platform != "linux-x86_64"
        || manifest.machine != host_machine()
        || manifest.bits != 64
        || manifest.abi != MANAGED_PAYLOAD_ABI
    {
        return Err(invalid(format!(
            "the payload is {} {} {} for {}, not CPython {MANAGED_PAYLOAD_VERSION} {MANAGED_PAYLOAD_ABI} on {}",
            manifest.version, manifest.platform, manifest.abi, manifest.machine, host_machine()
        )));
    }
    if manifest.glibc_ceiling != PAYLOAD_GLIBC_CEILING {
        return Err(invalid(format!(
            "the payload GLIBC ceiling {} is not the supported {PAYLOAD_GLIBC_CEILING} baseline",
            manifest.glibc_ceiling
        )));
    }
    if let Some(declared) = &manifest.elf_glibc_max {
        if compare_version(declared, PAYLOAD_GLIBC_CEILING).is_gt() {
            return Err(VenvError::PayloadGlibcTooNew {
                path: managed_payload_python_path(payload_root),
                required: declared.clone(),
                ceiling: PAYLOAD_GLIBC_CEILING,
            });
        }
    }
    if manifest.python.implementation != "cpython"
        || manifest.python.version != MANAGED_PAYLOAD_VERSION
        || manifest.python.major != 3
        || manifest.python.minor != 13
        || manifest.python.patch != 18
        || manifest.python.executable != PAYLOAD_PYTHON_RELATIVE
        || manifest.python.license != PAYLOAD_LICENSE_RELATIVE
    {
        return Err(invalid(
            "the manifest Python record does not name the pinned CPython 3.13.18 interpreter"
                .into(),
        ));
    }
    satisfy_manifest_pins(&manifest).map_err(&invalid)?;
    if manifest.files.len() != manifest.file_count {
        return Err(invalid(format!(
            "the manifest lists {} files but file_count is {}",
            manifest.files.len(),
            manifest.file_count
        )));
    }
    let mut listed: BTreeSet<String> = BTreeSet::new();
    let mut total_bytes = 0u64;
    for entry in &manifest.files {
        if !is_safe_payload_relative(&entry.path) {
            return Err(invalid(format!(
                "the manifest path {:?} is not a safe relative path",
                entry.path
            )));
        }
        if !listed.insert(entry.path.clone()) {
            return Err(invalid(format!("the manifest lists {} twice", entry.path)));
        }
        let path = payload_root.join(&entry.path);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            invalid(format!(
                "the payload file {} cannot be read: {error}",
                entry.path
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(invalid(format!(
                "the payload entry {} is not a regular file",
                entry.path
            )));
        }
        if metadata.len() != entry.size {
            return Err(invalid(format!(
                "the payload file {} is {} bytes; the manifest records {}",
                entry.path,
                metadata.len(),
                entry.size
            )));
        }
        let actual = sha256_of_file(&path)?;
        if !actual.eq_ignore_ascii_case(&entry.sha256) {
            return Err(invalid(format!(
                "the payload file {} has SHA-256 {actual}; the manifest records {}",
                entry.path, entry.sha256
            )));
        }
        total_bytes = total_bytes.saturating_add(entry.size);
    }
    if total_bytes != manifest.total_bytes {
        return Err(invalid(format!(
            "the payload files total {total_bytes} bytes; the manifest records {}",
            manifest.total_bytes
        )));
    }
    // Walk the tree to reject symlinks, special entries and unlisted files (for example a
    // bytecode cache or a partial extraction).
    let mut unexpected = Vec::new();
    let mut stack = vec![payload_root.to_path_buf()];
    let mut walked = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| invalid(format!("could not read {}: {error}", dir.display())))?;
        for entry in entries.flatten() {
            walked += 1;
            if walked > 50_000 {
                return Err(invalid(
                    "the payload contains an excessive entry count".into(),
                ));
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                invalid(format!("could not inspect {}: {error}", path.display()))
            })?;
            if metadata.file_type().is_symlink() {
                return Err(invalid(format!(
                    "the payload contains a symlink at {}",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            if !metadata.is_file() {
                return Err(invalid(format!(
                    "the payload contains a special entry at {}",
                    path.display()
                )));
            }
            let relative = path
                .strip_prefix(payload_root)
                .map(|value| value.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if relative == MANAGED_PAYLOAD_MANIFEST {
                continue;
            }
            if !listed.contains(&relative) {
                unexpected.push(relative);
                if unexpected.len() >= 8 {
                    break;
                }
            }
        }
        if !unexpected.is_empty() {
            break;
        }
    }
    if !unexpected.is_empty() {
        return Err(invalid(format!(
            "the payload contains unlisted files: {}",
            unexpected.join(", ")
        )));
    }
    if let Some(problem) = payload_license_problem(payload_root) {
        return Err(problem);
    }
    let bundled_notice =
        fs::read_to_string(payload_root.join(PAYLOAD_BUNDLED_TOOLS_RELATIVE)).unwrap_or_default();
    if !bundled_notice.contains("nxrecomp") {
        return Err(VenvError::PayloadLicenseMissing(
            payload_root.join(PAYLOAD_BUNDLED_TOOLS_RELATIVE),
        ));
    }
    for name in ["pillow", "numpy"] {
        if !bundled_notice.contains(name) {
            return Err(VenvError::PayloadInvalid {
                path: payload_root.join(PAYLOAD_BUNDLED_TOOLS_RELATIVE),
                reason: format!("the bundled-tools notice does not name the {name} dependency"),
            });
        }
    }
    let dependency_provenance = payload_root.join("licenses/DEPENDENCY-PROVENANCE.txt");
    let provenance_metadata = fs::symlink_metadata(&dependency_provenance)
        .map_err(|_| VenvError::PayloadLicenseMissing(dependency_provenance.clone()))?;
    if !provenance_metadata.is_file() || provenance_metadata.len() == 0 {
        return Err(VenvError::PayloadLicenseMissing(dependency_provenance));
    }
    for license in &manifest.licenses {
        if !is_safe_payload_relative(license) {
            return Err(invalid(format!(
                "the manifest licence path {license:?} is not a safe relative path"
            )));
        }
        let path = payload_root.join(license);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            invalid(format!(
                "the licence file {license} cannot be read: {error}"
            ))
        })?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(VenvError::PayloadLicenseMissing(path));
        }
    }
    let python = managed_payload_python_path(payload_root);
    if !python.is_file() || !is_elf(&python) {
        return Err(VenvError::PayloadInvalid {
            path: python,
            reason: "the interpreter is missing or is not a native Linux ELF".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&python)
            .map_err(|error| invalid(format!("could not read {}: {error}", python.display())))?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(VenvError::PayloadInvalid {
                path: python,
                reason: "the interpreter has no execute permission".into(),
            });
        }
    }
    let root_canonical = canonical_or_original(payload_root);
    let python_canonical = canonical_or_original(&python);
    let expected_root = root_canonical.join(PAYLOAD_PYTHON_DIR);
    if !python_canonical.starts_with(&expected_root) {
        return Err(VenvError::PayloadInvalid {
            path: python,
            reason: format!(
                "the interpreter resolves to {}, outside the payload directory {}",
                python_canonical.display(),
                expected_root.display()
            ),
        });
    }
    if let Err(reason) = crate::setup::host_env::host_elf_problem(&python) {
        return Err(VenvError::PayloadInvalid {
            path: python,
            reason: format!("the payload interpreter is not a native host ELF: {reason}"),
        });
    }
    // A payload interpreter must never be able to fall back to a source build: no Python.h is
    // shipped, and every ELF in the tree stays within the supported GLIBC baseline.
    let mut max_glibc: Option<String> = None;
    let payload_python_dir = payload_root.join(PAYLOAD_PYTHON_DIR);
    let mut elf_candidates = vec![python.clone()];
    collect_payload_elfs(&payload_python_dir.join("lib"), &mut elf_candidates, 0);
    let mut seen_elfs: BTreeSet<PathBuf> = BTreeSet::new();
    for candidate in elf_candidates {
        if !seen_elfs.insert(candidate.clone()) {
            continue;
        }
        let required =
            elf_glibc_requirement(&candidate).map_err(|reason| VenvError::PayloadInvalid {
                path: candidate.clone(),
                reason,
            })?;
        if let Some(version) = required {
            let replace = max_glibc
                .as_deref()
                .is_none_or(|current| compare_version(&version, current).is_gt());
            if replace {
                max_glibc = Some(version);
            }
        }
    }
    if let Some(required) = &max_glibc {
        if compare_version(required, PAYLOAD_GLIBC_CEILING).is_gt() {
            return Err(VenvError::PayloadGlibcTooNew {
                path: python,
                required: required.clone(),
                ceiling: PAYLOAD_GLIBC_CEILING,
            });
        }
    }
    let info = probe_python(runner, &python, payload_root, cancel, log)?;
    if info.implementation != "cpython"
        || info.major != 3
        || info.minor != 13
        || info.patch != 18
        || info.full_version_label() != manifest.python.version
        || normalize_machine(&info.machine) != manifest.machine
        || info.bits != 64
        || info.soabi != manifest.abi
    {
        return Err(VenvError::PayloadInvalid {
            path: python,
            reason: format!(
                "the interpreter probe reported {} {}.{}.{} ({}-bit, SOABI {}), not CPython {MANAGED_PAYLOAD_VERSION} {MANAGED_PAYLOAD_ABI}",
                info.implementation,
                info.major,
                info.minor,
                info.patch,
                info.bits,
                if info.soabi.is_empty() { "<none>" } else { info.soabi.as_str() }
            ),
        });
    }
    evaluate_payload_python(&info).map_err(|reason| VenvError::PayloadInvalid {
        path: python.clone(),
        reason: format!("the managed payload interpreter is unsupported: {reason}"),
    })?;
    let layout = VenvLayout {
        root: payload_python_dir,
        python: python.clone(),
    };
    let validate = payload_validate_command(&layout, &python, IMPORT_SNIPPET);
    let output = run_output(runner, &validate, cancel, log)?;
    if output.status != 0 {
        return Err(VenvError::PayloadImportsFailed {
            path: python,
            detail: format!(
                "the import check exited with status {}{}",
                output.status,
                output_detail(&output)
            ),
        });
    }
    let license = payload_root.join(PAYLOAD_LICENSE_RELATIVE);
    let _ = writeln!(
        log,
        "python: verified managed Python payload {} (CPython {}; SOABI {}; max GLIBC {}; {} pinned binary wheels; license {}); reusing it offline without a venv or pip",
        payload_root.display(),
        info.full_version_label(),
        info.soabi,
        max_glibc.as_deref().unwrap_or("none"),
        manifest.dependencies.len(),
        license.display()
    );
    Ok(Some(PayloadPython {
        root: layout.root,
        python,
        info,
        license,
        max_glibc,
    }))
}

/// One interpreter selected for venv provisioning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonSelection {
    pub path: PathBuf,
    pub info: PythonInfo,
    pub packages: Vec<&'static str>,
    pub alternative_used: bool,
    pub primary_reason: Option<String>,
}

fn probe_with(
    python: &Path,
    probe: &mut dyn FnMut(&Path) -> Result<PythonInfo, VenvError>,
) -> Result<PythonInfo, VenvError> {
    probe(python)
}

/// Select the requested interpreter when it is supported; otherwise try the supplied alternatives
/// in order when `allow_alternatives` is true.
pub fn select_interpreter_with(
    primary: &Path,
    alternatives: &[PathBuf],
    allow_alternatives: bool,
    probe: &mut dyn FnMut(&Path) -> Result<PythonInfo, VenvError>,
) -> Result<PythonSelection, VenvError> {
    let info = probe_with(primary, probe)?;
    match evaluate_python(&info) {
        Ok(packages) => Ok(PythonSelection {
            path: primary.to_path_buf(),
            info,
            packages,
            alternative_used: false,
            primary_reason: None,
        }),
        Err(reason) => {
            if !allow_alternatives {
                return Err(VenvError::UnsupportedInterpreter {
                    path: primary.to_path_buf(),
                    version: info.version_label(),
                    reason,
                });
            }
            let mut seen = BTreeSet::new();
            if let Ok(canonical) = fs::canonicalize(primary) {
                seen.insert(canonical);
            } else {
                seen.insert(primary.to_path_buf());
            }
            let mut tried = Vec::new();
            for candidate in alternatives {
                if candidate == primary {
                    continue;
                }
                let key = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.clone());
                if !seen.insert(key) {
                    continue;
                }
                match probe_with(candidate, probe) {
                    Ok(candidate_info) => match evaluate_python(&candidate_info) {
                        Ok(packages) => {
                            return Ok(PythonSelection {
                                path: candidate.clone(),
                                info: candidate_info,
                                packages,
                                alternative_used: true,
                                primary_reason: Some(reason),
                            })
                        }
                        Err(candidate_reason) => {
                            tried.push(format!("{}: {candidate_reason}", candidate.display()));
                        }
                    },
                    Err(error) => tried.push(format!("{}: {error}", candidate.display())),
                }
            }
            let suffix = if tried.is_empty() {
                "no alternative interpreter was found on PATH or in a supported Homebrew prefix"
                    .to_string()
            } else {
                format!("tried alternatives: {}", tried.join("; "))
            };
            Err(VenvError::UnsupportedInterpreter {
                path: primary.to_path_buf(),
                version: info.version_label(),
                reason: format!("{reason}; {suffix}"),
            })
        }
    }
}

/// Interpreters discovered on the effective PATH (including a validated Homebrew prefix).
pub fn interpreter_candidates() -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for dir in crate::setup::host_env::process_path_dirs() {
        for name in [
            "python3",
            "python3.14",
            "python3.13",
            "python3.12",
            "python3.11",
            "python3.10",
            "python3.15",
            "python3.9",
            "python",
        ] {
            let candidate = dir.join(name);
            if !candidate.is_file() || !is_elf(&candidate) {
                continue;
            }
            let key = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if seen.insert(key) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Inputs for [`ensure_venv`]. `host_python` is the native interpreter found by the doctor, or
/// `None` when no host interpreter is available and only a bundled managed payload can satisfy
/// Setup.
#[derive(Clone, Debug)]
pub struct VenvOptions<'a> {
    pub install_root: &'a Path,
    /// The payload root (`<install>/app` in a package) that carries the pure-Python `nxrecomp`.
    pub payload_root: &'a Path,
    pub host_python: Option<&'a Path>,
    /// False makes a missing venv a hard error instead of invoking `python -m venv`/pip. The
    /// orchestrator sets this from `SetupRunOptions::managed_venv`; hermetic tests disable it.
    pub allow_provision: bool,
    /// Try the listed alternative interpreters when the requested one is unsupported. `None`
    /// uses [`interpreter_candidates`] from the effective PATH/Homebrew discovery.
    pub alternatives: Option<&'a [PathBuf]>,
    /// Explicit user overrides stay authoritative and never fall back silently.
    pub allow_alternatives: bool,
    /// Reuse a validated interpreter bundled in the verified upstream payload or the managed
    /// launcher payload when one exists.
    pub use_payload: bool,
    /// Launcher-bundled managed Python payload root, verified against its pinned manifest.
    pub managed_payload: Option<&'a Path>,
    /// Test-only expected manifest digest override; production passes `None` and uses
    /// [`MANAGED_PAYLOAD_MANIFEST_SHA256`].
    pub managed_payload_digest: Option<&'a str>,
    /// The caller supplied an explicit interpreter override; reuse only a venv written by it.
    pub explicit_override: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VenvSource {
    /// The verified upstream payload interpreter, used in place with its own site-packages.
    Payload,
    /// The launcher-bundled managed Python payload, used in place after manifest verification.
    ManagedPayload,
    /// `<install>/work/python-venv` created from a host interpreter.
    Venv,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenvProvision {
    pub layout: VenvLayout,
    pub reused: bool,
    pub source: VenvSource,
    pub nxrecomp: Option<PathBuf>,
    pub host_python: PathBuf,
    pub python_version: String,
    pub packages: Vec<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VenvError {
    /// No verified managed payload and no native host interpreter are available for provisioning.
    InterpreterMissing(String),
    /// The configured host interpreter is not a native ELF executable.
    NotNative {
        path: PathBuf,
    },
    /// The interpreter could not be executed or did not answer the version/ABI probe.
    ProbeFailed {
        path: PathBuf,
        detail: String,
    },
    /// The interpreter is native but its version, ABI, architecture or venv support is not usable.
    UnsupportedInterpreter {
        path: PathBuf,
        version: String,
        reason: String,
    },
    ProvisioningDisabled,
    CreateFailed(String),
    PipFailed(String),
    ValidationFailed(String),
    /// A bundled payload directory exists but its interpreter or manifest is absent.
    PayloadMissing(PathBuf),
    /// A bundled upstream or managed interpreter failed path, architecture, licence, integrity
    /// or ELF validation.
    PayloadInvalid {
        path: PathBuf,
        reason: String,
    },
    /// The bundled upstream interpreter does not carry the required PSF and bundled-tool licences.
    PayloadLicenseMissing(PathBuf),
    /// The bundled upstream interpreter imports symbols newer than the supported GLIBC baseline.
    PayloadGlibcTooNew {
        path: PathBuf,
        required: String,
        ceiling: &'static str,
    },
    /// The bundled upstream interpreter runs but cannot import the required modules.
    PayloadImportsFailed {
        path: PathBuf,
        detail: String,
    },
    MissingSitePackages(PathBuf),
    /// The payload's `nxrecomp` package has no sibling `games/` directory, so
    /// `nxrecomp.config.load_game('xc2ns2')` would resolve a path that does not exist.
    MissingGameConfig(PathBuf),
    Io(String),
}

impl std::fmt::Display for VenvError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VenvError::InterpreterMissing(detail) => formatter.write_str(detail),
            VenvError::NotNative { path } => write!(
                formatter,
                "{} is not a native Linux ELF interpreter; a Windows python.exe cannot host the managed venv",
                path.display()
            ),
            VenvError::ProbeFailed { path, detail } => write!(
                formatter,
                "could not identify the Python interpreter at {}: {detail}",
                path.display()
            ),
            VenvError::UnsupportedInterpreter {
                path,
                version,
                reason,
            } => write!(
                formatter,
                "Python {version} at {} is not supported for the managed venv: {reason}",
                path.display()
            ),
            VenvError::ProvisioningDisabled => {
                formatter.write_str("the managed Python venv is absent and provisioning is disabled")
            }
            VenvError::CreateFailed(detail) => {
                write!(formatter, "could not create the managed Python venv: {detail}")
            }
            VenvError::PipFailed(detail) => write!(
                formatter,
                "could not install the pinned Python packages (capstone, lz4, zstandard, pillow, numpy) into the managed Python venv: {detail}"
            ),
            VenvError::ValidationFailed(detail) => write!(
                formatter,
                "the managed Python venv cannot import capstone, lz4.block, zstandard, nxrecomp, PIL or numpy: {detail}"
            ),
            VenvError::PayloadMissing(path) => write!(
                formatter,
                "the bundled managed Python payload is missing its manifest at {}",
                path.display()
            ),
            VenvError::PayloadInvalid { path, reason } => write!(
                formatter,
                "the bundled Python payload {} was rejected: {reason}",
                path.display()
            ),
            VenvError::PayloadLicenseMissing(path) => write!(
                formatter,
                "the bundled upstream Python payload licence is missing or incomplete at {}",
                path.display()
            ),
            VenvError::PayloadGlibcTooNew {
                path,
                required,
                ceiling,
            } => write!(
                formatter,
                "the bundled upstream Python interpreter {} requires GLIBC_{required}, above the supported {ceiling} baseline",
                path.display()
            ),
            VenvError::PayloadImportsFailed { path, detail } => write!(
                formatter,
                "the bundled Python interpreter {} cannot import its required modules: {detail}",
                path.display()
            ),
            VenvError::MissingSitePackages(path) => write!(
                formatter,
                "{} has no discoverable site-packages directory",
                path.display()
            ),
            VenvError::MissingGameConfig(path) => write!(
                formatter,
                "{} is missing: nxrecomp.config.load_game('xc2ns2') reads games/<name>/config.py beside the nxrecomp package",
                path.display()
            ),
            VenvError::Io(detail) => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for VenvError {}

fn run_output(
    runner: &dyn CommandRunner,
    command: &AdapterCommand,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<crate::setup::native_link::CommandOutput, VenvError> {
    let _ = writeln!(log, "$ {}", command.display_line());
    runner
        .run_cancellable(command, cancel, log)
        .map_err(VenvError::Io)
}

fn output_detail(output: &crate::setup::native_link::CommandOutput) -> String {
    let text = output
        .stderr
        .lines()
        .rev()
        .chain(output.stdout.lines().rev())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let text: String = text.chars().take(240).collect();
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

fn probe_python(
    runner: &dyn CommandRunner,
    python: &Path,
    cwd: &Path,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<PythonInfo, VenvError> {
    let command = command(
        python.to_path_buf(),
        vec![
            "-E".to_string(),
            "-s".to_string(),
            "-B".to_string(),
            "-c".to_string(),
            PYTHON_PROBE_SNIPPET.to_string(),
        ],
        cwd.to_path_buf(),
    );
    let output = run_output(runner, &command, cancel, log).map_err(|error| match error {
        VenvError::Io(detail) => VenvError::ProbeFailed {
            path: python.to_path_buf(),
            detail,
        },
        other => other,
    })?;
    if output.status != 0 {
        return Err(VenvError::ProbeFailed {
            path: python.to_path_buf(),
            detail: format!(
                "probe exited with status {}{}",
                output.status,
                output_detail(&output)
            ),
        });
    }
    PythonInfo::parse(&output.stdout).map_err(|detail| VenvError::ProbeFailed {
        path: python.to_path_buf(),
        detail,
    })
}

fn remove_path(path: &Path) -> Result<(), VenvError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => if metadata.is_dir() && !metadata.file_type().is_symlink() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
        .map_err(|error| VenvError::Io(format!("could not remove {}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VenvError::Io(format!(
            "could not inspect {}: {error}",
            path.display()
        ))),
    }
}

fn layout_at_root(root: PathBuf) -> VenvLayout {
    let python = if cfg!(windows) {
        root.join("Scripts").join("python.exe")
    } else {
        root.join("bin").join("python")
    };
    VenvLayout { root, python }
}

struct StagingGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = remove_path(&self.path);
        }
    }
}

fn set_aside(root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .map(|name| format!("{}.new", name.to_string_lossy()))
        .unwrap_or_else(|| "python-venv.new".to_string());
    root.with_file_name(name)
}

fn previous_path(root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .map(|name| format!("{}.old", name.to_string_lossy()))
        .unwrap_or_else(|| "python-venv.old".to_string());
    root.with_file_name(name)
}

fn rollback_publish(root: &Path, backup: &Path) {
    let _ = remove_path(root);
    if backup.exists() {
        let _ = fs::rename(backup, root);
    }
}

fn recorded_venv_source(root: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(root.join(VENV_SOURCE_MARKER)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("source")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
}

fn write_venv_source_marker(
    root: &Path,
    host_python: &Path,
    version: &str,
    packages: &[&str],
) -> Result<(), VenvError> {
    let value = serde_json::json!({
        "schema": 1,
        "kind": "venv",
        "source": host_python.to_string_lossy(),
        "version": version,
        "packages": packages,
    });
    fs::write(root.join(VENV_SOURCE_MARKER), format!("{value}\n")).map_err(|error| {
        VenvError::Io(format!(
            "could not write the managed venv source record in {}: {error}",
            root.display()
        ))
    })
}

/// Reuse a valid managed venv, otherwise provision a replacement in a sibling staging directory
/// and publish it only after its imports validate. An existing venv is never cleared or removed
/// before the replacement is complete; a failed attempt leaves it untouched for a safe Resume.
///
/// Resolution order:
/// 1. A validated interpreter already bundled in the verified upstream payload is used in place
///    with its own site-packages; this needs no venv, pip or network.
/// 2. The launcher-bundled managed Python payload is verified against its pinned manifest,
///    architecture, ABI, GLIBC baseline, licences and imports, then used in place offline.
/// 3. An existing valid `<install>/work/python-venv` is reused, unless an explicit interpreter
///    override names a different source interpreter.
/// 4. A new venv is staged from the selected host interpreter with the pinned binary wheels.
pub fn ensure_venv(
    runner: &dyn CommandRunner,
    options: &VenvOptions<'_>,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<VenvProvision, VenvError> {
    let layout = VenvLayout::for_install(options.install_root);
    let staging_root = set_aside(&layout.root);
    let backup_root = previous_path(&layout.root);

    // A process interrupted between moving the old venv aside and publishing the new one leaves
    // the previous tree at `<venv>.old`. Restore it before deciding whether a working venv exists.
    if !layout.root.exists()
        && backup_root.exists()
        && fs::rename(&backup_root, &layout.root).is_ok()
    {
        let _ = writeln!(
            log,
            "venv: restored the previous venv at {} after an interrupted replacement",
            layout.root.display()
        );
    }

    let mut payload_error: Option<VenvError> = None;
    if options.use_payload && !options.explicit_override {
        match verify_payload_python(runner, options.payload_root, cancel, log) {
            Ok(Some(payload)) => {
                if backup_root.exists() {
                    let _ = remove_path(&backup_root);
                }
                return Ok(VenvProvision {
                    layout: VenvLayout {
                        root: payload.root,
                        python: payload.python.clone(),
                    },
                    reused: true,
                    source: VenvSource::Payload,
                    nxrecomp: nxrecomp_source(options.payload_root),
                    host_python: payload.python,
                    python_version: payload.info.version_label(),
                    packages: PIP_PACKAGES.to_vec(),
                });
            }
            Ok(None) => {}
            Err(error) => {
                let _ = writeln!(
                    log,
                    "python: bundled upstream payload interpreter was rejected: {error}; trying the managed Python payload"
                );
                if !options.allow_provision {
                    return Err(error);
                }
                payload_error = Some(error);
            }
        }
        if let Some(root) = options.managed_payload {
            let expected_digest = options
                .managed_payload_digest
                .unwrap_or(MANAGED_PAYLOAD_MANIFEST_SHA256);
            match verify_managed_python_payload_with(runner, root, cancel, log, expected_digest) {
                Ok(Some(payload)) => {
                    if backup_root.exists() {
                        let _ = remove_path(&backup_root);
                    }
                    return Ok(VenvProvision {
                        layout: VenvLayout {
                            root: payload.root,
                            python: payload.python.clone(),
                        },
                        reused: true,
                        source: VenvSource::ManagedPayload,
                        nxrecomp: nxrecomp_source(root),
                        host_python: payload.python,
                        python_version: payload.info.full_version_label(),
                        packages: PIP_PACKAGES.to_vec(),
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = writeln!(
                        log,
                        "python: managed Python payload at {} was rejected: {error}; using a managed venv",
                        root.display()
                    );
                    if !options.allow_provision {
                        return Err(error);
                    }
                    if payload_error.is_none() {
                        payload_error = Some(error);
                    }
                }
            }
        }
    } else if options.explicit_override {
        let upstream_payload = payload_python_candidate(options.payload_root).is_some();
        let managed_payload = options
            .managed_payload
            .is_some_and(|root| root.join(MANAGED_PAYLOAD_MANIFEST).is_file());
        if upstream_payload || managed_payload {
            let _ = writeln!(
                log,
                "python: explicit interpreter override is authoritative; bundled Python payloads are ignored"
            );
        }
    }

    let host_python = options.host_python;
    let explicit_source_changed = options.explicit_override
        && layout.is_native()
        && host_python.is_some_and(|host| {
            recorded_venv_source(&layout.root).is_none_or(|recorded| !same_path(&recorded, host))
        });
    if explicit_source_changed {
        if let Some(host) = host_python {
            let _ = writeln!(
                log,
                "venv: the explicit interpreter override {} differs from the recorded venv source; provisioning a replacement",
                host.display()
            );
        }
    }

    let host_for_plan = host_python.unwrap_or_else(|| Path::new(""));
    let plan = command_plan(&layout, host_for_plan);
    if layout.is_native() && !explicit_source_changed {
        match configure_nxrecomp(&layout, options.payload_root) {
            Ok(nxrecomp) => {
                let output = run_output(runner, &plan.validate, cancel, log)?;
                if output.status == 0 {
                    if backup_root.exists() {
                        let _ = remove_path(&backup_root);
                    }
                    let _ = writeln!(
                        log,
                        "venv: reusing {} (capstone/lz4/zstandard/nxrecomp/PIL/numpy importable)",
                        layout.python.display()
                    );
                    return Ok(VenvProvision {
                        layout,
                        reused: true,
                        source: VenvSource::Venv,
                        nxrecomp,
                        host_python: host_python.map(Path::to_path_buf).unwrap_or_default(),
                        python_version: "existing".to_string(),
                        packages: PIP_PACKAGES.to_vec(),
                    });
                }
                let _ = writeln!(
                    log,
                    "venv: {} failed validation (status {}); provisioning a replacement",
                    layout.python.display(),
                    output.status
                );
            }
            // A missing games/ directory is a payload defect, not a stale venv: recreating the
            // venv would only spend a pip install before failing at the same check.
            Err(error @ VenvError::MissingGameConfig(_)) => return Err(error),
            Err(error) => {
                let _ = writeln!(log, "venv: {error}; provisioning a replacement");
            }
        }
    }

    if !options.allow_provision {
        return Err(payload_error.unwrap_or(VenvError::ProvisioningDisabled));
    }
    let Some(host_python) = host_python else {
        return Err(payload_error.unwrap_or_else(|| {
            VenvError::InterpreterMissing(
                "no verified managed Python payload and no native host CPython 3.11 through 3.14 is available; set XC2_PYTHON to a compatible native interpreter".into(),
            )
        }));
    };
    if !host_python.is_file() || !is_elf(host_python) {
        if !options.explicit_override {
            if let Some(error) = payload_error {
                return Err(error);
            }
        }
        return Err(VenvError::NotNative {
            path: host_python.to_path_buf(),
        });
    }
    if let Err(reason) = crate::setup::host_env::host_elf_problem(host_python) {
        return Err(VenvError::UnsupportedInterpreter {
            path: host_python.to_path_buf(),
            version: "unknown".to_string(),
            reason: format!("interpreter ELF architecture check failed: {reason}"),
        });
    }

    let discovered = if options.alternatives.is_none() {
        Some(interpreter_candidates())
    } else {
        None
    };
    let alternatives: &[PathBuf] = match options.alternatives {
        Some(list) => list,
        None => discovered.as_deref().unwrap_or(&[]),
    };
    let selection = {
        let mut probe =
            |python: &Path| probe_python(runner, python, options.install_root, cancel, log);
        select_interpreter_with(
            host_python,
            alternatives,
            options.allow_alternatives,
            &mut probe,
        )?
    };
    if selection.alternative_used {
        let _ = writeln!(
            log,
            "python: {} is unsupported ({}); using compatible alternative {} (CPython {})",
            host_python.display(),
            selection
                .primary_reason
                .as_deref()
                .unwrap_or("incompatible interpreter"),
            selection.path.display(),
            selection.info.version_label()
        );
    }
    let _ = writeln!(
        log,
        "python: using CPython {} at {} for the managed venv",
        selection.info.version_label(),
        selection.path.display()
    );
    if !selection.info.headers_present {
        let _ = writeln!(
            log,
            "python: Python.h is missing at {}; the pinned binary wheels do not require it",
            selection.info.include_note()
        );
    }

    if let Some(parent) = staging_root.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            VenvError::Io(format!("could not create {}: {error}", parent.display()))
        })?;
    }
    if staging_root.exists() {
        remove_path(&staging_root)?;
    }
    let staging_layout = layout_at_root(staging_root.clone());
    let plan = command_plan(&staging_layout, &selection.path);
    let mut guard = StagingGuard {
        path: staging_root.clone(),
        keep: false,
    };

    let output = run_output(runner, &plan.create, cancel, log)?;
    if output.status != 0 {
        return Err(VenvError::CreateFailed(format!(
            "{} -m venv exited with status {} at {}{}",
            selection.path.display(),
            output.status,
            staging_root.display(),
            output_detail(&output)
        )));
    }

    configure_nxrecomp(&staging_layout, options.payload_root)?;
    let output = run_output(runner, &plan.install, cancel, log)?;
    if output.status != 0 {
        let detail = if !selection.info.headers_present {
            format!(
                "pip install exited with status {} for {}; Python.h is missing at {}, so a source build would also fail",
                output.status,
                selection.packages.join(", "),
                selection.info.include_note()
            )
        } else {
            format!(
                "pip install exited with status {} for {}; the launcher installs the validated binary wheels only{}",
                output.status,
                selection.packages.join(", "),
                output_detail(&output)
            )
        };
        return Err(VenvError::PipFailed(detail));
    }
    write_venv_source_marker(
        &staging_layout.root,
        &selection.path,
        &selection.info.version_label(),
        &selection.packages,
    )?;
    let output = run_output(runner, &plan.validate, cancel, log)?;
    if output.status != 0 {
        return Err(VenvError::ValidationFailed(format!(
            "staging import check exited with status {}{}",
            output.status,
            output_detail(&output)
        )));
    }

    if backup_root.exists() {
        remove_path(&backup_root)?;
    }
    let had_previous = layout.root.exists();
    if had_previous {
        fs::rename(&layout.root, &backup_root).map_err(|error| {
            VenvError::Io(format!(
                "could not move the previous venv {} aside: {error}",
                layout.root.display()
            ))
        })?;
    }
    if let Err(error) = fs::rename(&staging_root, &layout.root) {
        if had_previous {
            let _ = fs::rename(&backup_root, &layout.root);
        }
        return Err(VenvError::Io(format!(
            "could not publish the new venv at {}: {error}",
            layout.root.display()
        )));
    }
    guard.keep = true;

    let nxrecomp = match configure_nxrecomp(&layout, options.payload_root) {
        Ok(nxrecomp) => nxrecomp,
        Err(error) => {
            rollback_publish(&layout.root, &backup_root);
            return Err(error);
        }
    };
    let final_plan = command_plan(&layout, &selection.path);
    let output = run_output(runner, &final_plan.validate, cancel, log)?;
    if output.status != 0 {
        let detail = format!(
            "final import check exited with status {}{}",
            output.status,
            output_detail(&output)
        );
        rollback_publish(&layout.root, &backup_root);
        return Err(VenvError::ValidationFailed(detail));
    }
    if backup_root.exists() {
        if let Err(error) = remove_path(&backup_root) {
            let _ = writeln!(
                log,
                "warning: could not remove the previous venv {}: {error}",
                backup_root.display()
            );
        }
    }
    let _ = writeln!(
        log,
        "venv: provisioned {} with CPython {} from {} ({}; managed, no system site-packages)",
        layout.python.display(),
        selection.info.version_label(),
        selection.path.display(),
        selection.packages.join(", ")
    );
    Ok(VenvProvision {
        layout,
        reused: false,
        source: VenvSource::Venv,
        nxrecomp,
        host_python: selection.path,
        python_version: selection.info.version_label(),
        packages: selection.packages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-venv-{}-{tag}-{}",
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

    #[test]
    fn command_plan_uses_the_managed_venv_and_never_system_site_packages() {
        let layout = VenvLayout::for_install(Path::new("/g"));
        let host = Path::new("/usr/bin/python3");
        let plan = command_plan(&layout, host);

        assert_eq!(layout.root, PathBuf::from("/g/work/python-venv"));
        assert_eq!(
            layout.python,
            PathBuf::from("/g/work/python-venv/bin/python")
        );
        assert_eq!(plan.create.program, host);
        assert_eq!(
            plan.create.args,
            vec![
                "-E".to_string(),
                "-s".to_string(),
                "-m".to_string(),
                "venv".to_string(),
                "--clear".to_string(),
                "/g/work/python-venv".to_string()
            ]
        );
        assert!(!plan
            .create
            .args
            .iter()
            .any(|arg| arg == "--system-site-packages"));

        assert_eq!(plan.install.program, layout.python);
        assert!(plan
            .install
            .args
            .windows(2)
            .any(|pair| pair[0] == "-m" && pair[1] == "pip"));
        for package in PIP_PACKAGES {
            assert!(
                plan.install.args.iter().any(|arg| arg == package),
                "missing pinned package {package}"
            );
            assert!(package.contains("=="), "packages must be pinned: {package}");
        }
        assert!(plan
            .install
            .args
            .iter()
            .any(|arg| arg == "--only-binary=:all:"));
        assert!(!plan.install.args.iter().any(|arg| arg == "--upgrade"));
        assert!(!plan
            .install
            .args
            .iter()
            .any(|arg| arg == "--break-system-packages"));
        assert_eq!(plan.validate.program, layout.python);
        assert_eq!(plan.validate.args[0], "-E");
        assert_eq!(plan.validate.args[1], "-s");
        assert_eq!(plan.validate.args[2], "-c");
        assert_eq!(plan.validate.args[3], IMPORT_SNIPPET);
        assert!(plan.validate.args[3].contains("nxrecomp"));
        assert!(plan
            .create
            .env
            .iter()
            .any(|(key, value)| key == "PYTHONNOUSERSITE" && value == "1"));
    }

    #[test]
    fn nxrecomp_source_is_the_payload_pure_python_package_not_pypi() {
        let root = TempDir::new("nx-source");
        let payload = root.path().join("app");
        let bundled = payload.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&bundled).unwrap();
        fs::write(bundled.join("__init__.py"), b"").unwrap();
        assert_eq!(nxrecomp_source(&payload), Some(bundled.clone()));

        let fallback = payload.join("third_party/nxrecomp/recomp/nxrecomp");
        fs::create_dir_all(&fallback).unwrap();
        fs::write(fallback.join("__init__.py"), b"").unwrap();
        let empty_bundled = root.path().join("other");
        fs::create_dir_all(&empty_bundled).unwrap();
        assert_eq!(nxrecomp_source(&empty_bundled), None);
    }

    #[cfg(unix)]
    #[test]
    fn configure_nxrecomp_links_the_package_and_its_games_sibling() {
        let root = TempDir::new("nx-link");
        let layout = VenvLayout::for_install(root.path());
        let site = layout.root.join("lib/python3.14/site-packages");
        fs::create_dir_all(&site).unwrap();
        let payload = root.path().join("app");
        let source = payload.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("__init__.py"), b"").unwrap();
        let games = source.parent().unwrap().join("games");
        fs::create_dir_all(games.join("xc2ns2")).unwrap();
        fs::write(games.join("xc2ns2/config.py"), b"class Config: pass\n").unwrap();

        let linked = configure_nxrecomp(&layout, &payload).unwrap();
        assert_eq!(linked, Some(source.clone()));
        let link_dir = layout.root.join(NXRECOMP_LINK_DIR);
        assert_eq!(fs::read_link(link_dir.join("nxrecomp")).unwrap(), source);
        assert_eq!(
            fs::read_link(link_dir.join(NXRECOMP_GAMES_DIR)).unwrap(),
            games
        );
        // The path `nxrecomp.config.load_game('xc2ns2')` computes at runtime
        // (`dirname(dirname(nxrecomp/config.py))/games/xc2ns2/config.py`), seen through the links.
        assert!(link_dir.join("games/xc2ns2/config.py").is_file());
        let pth = site.join(NXRECOMP_PTH);
        assert_eq!(
            fs::read_to_string(&pth).unwrap(),
            format!("{}\n", link_dir.display())
        );
        assert_eq!(site_packages(&layout), Some(site));
    }

    #[cfg(unix)]
    #[test]
    fn a_nxrecomp_package_without_a_games_sibling_is_reported_before_lift() {
        let root = TempDir::new("nx-no-games");
        let layout = VenvLayout::for_install(root.path());
        fs::create_dir_all(layout.root.join("lib/python3.14/site-packages")).unwrap();
        let payload = root.path().join("app");
        let source = payload.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("__init__.py"), b"").unwrap();

        let error = configure_nxrecomp(&layout, &payload).unwrap_err();
        let VenvError::MissingGameConfig(path) = &error else {
            panic!("expected MissingGameConfig, got {error:?}");
        };
        assert_eq!(*path, source.parent().unwrap().join("games"));
        assert!(
            error.to_string().contains("nxrecomp.config.load_game"),
            "{error}"
        );
    }

    #[test]
    fn missing_site_packages_is_reported_not_guessed() {
        let root = TempDir::new("nx-missing-site");
        let layout = VenvLayout::for_install(root.path());
        let payload = root.path().join("app");
        let source = payload.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("__init__.py"), b"").unwrap();
        let error = configure_nxrecomp(&layout, &payload).unwrap_err();
        assert!(matches!(error, VenvError::MissingSitePackages(_)));
    }

    struct RecordingRunner {
        calls: std::cell::RefCell<Vec<AdapterCommand>>,
        statuses: Vec<i32>,
    }

    impl RecordingRunner {
        fn new(statuses: Vec<i32>) -> Self {
            Self {
                calls: std::cell::RefCell::new(Vec::new()),
                statuses,
            }
        }
    }

    impl CommandRunner for RecordingRunner {
        fn run(
            &self,
            command: &AdapterCommand,
        ) -> Result<crate::setup::native_link::CommandOutput, String> {
            let mut calls = self.calls.borrow_mut();
            let status = self.statuses.get(calls.len()).copied().unwrap_or(0);
            calls.push(command.clone());
            Ok(crate::setup::native_link::CommandOutput {
                status,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn fake_venv(root: &Path) -> VenvLayout {
        let layout = VenvLayout::for_install(root);
        if let Some(parent) = layout.python.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&layout.python, b"\x7fELF\x02\x01\x01\x00rest").unwrap();
        fs::create_dir_all(layout.root.join("lib/python3.14/site-packages")).unwrap();
        layout
    }

    fn fake_payload(root: &Path) -> PathBuf {
        let payload = root.join("app");
        let source = payload.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("__init__.py"), b"").unwrap();
        // The payload always carries the per-game configs beside the package; without them
        // `load_game('xc2ns2')` cannot resolve its config.
        let games = source.parent().unwrap().join("games");
        fs::create_dir_all(games.join("xc2ns2")).unwrap();
        fs::write(games.join("xc2ns2/config.py"), b"class Config: pass\n").unwrap();
        payload
    }

    #[test]
    fn a_valid_venv_is_reused_and_only_the_import_check_runs() {
        let root = TempDir::new("reuse");
        let layout = fake_venv(root.path());
        let payload = fake_payload(root.path());
        let runner = RecordingRunner::new(vec![0]);
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(Path::new("/usr/bin/python3")),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();

        assert!(provision.reused);
        assert_eq!(provision.layout.python, layout.python);
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1, "only the import check may run");
        assert_eq!(
            calls[0].args,
            vec![
                "-E".to_string(),
                "-s".to_string(),
                "-c".to_string(),
                IMPORT_SNIPPET.into()
            ]
        );
        // The nxrecomp path is repaired during the reuse, not assumed.
        let pth = layout
            .root
            .join("lib/python3.14/site-packages")
            .join(NXRECOMP_PTH);
        assert!(pth.is_file());
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("reusing"), "{text}");
    }

    #[test]
    fn an_absent_venv_is_a_hard_error_when_provisioning_is_disabled() {
        let root = TempDir::new("no-provision");
        let payload = fake_payload(root.path());
        let runner = RecordingRunner::new(vec![0]);
        let mut log = Vec::new();
        let error = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(Path::new("/usr/bin/python3")),
                allow_provision: false,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(error, VenvError::ProvisioningDisabled));
        // Hermetic: no process was started, so `cargo test` cannot invoke pip.
        assert!(runner.calls.borrow().is_empty());
    }
    fn python_info_toml(
        minor: u32,
        include: &Path,
        headers: bool,
        implementation: &str,
        machine: &str,
        venv: bool,
    ) -> PythonInfo {
        PythonInfo {
            implementation: implementation.to_string(),
            major: 3,
            minor,
            patch: 0,
            machine: machine.to_string(),
            bits: 64,
            venv_available: venv,
            include_dir: Some(include.to_path_buf()),
            headers_present: headers,
            soabi: format!("cpython-3{minor}-x86_64-linux-gnu"),
        }
    }

    #[test]
    fn interpreter_compatibility_uses_the_pinned_wheel_matrix_and_header_state() {
        let root = TempDir::new("compat");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let supported = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        assert_eq!(evaluate_python(&supported).unwrap(), PIP_PACKAGES);

        let new_abi_no_headers =
            python_info_toml(15, &include, false, "cpython", &host_machine(), true);
        let reason = evaluate_python(&new_abi_no_headers).unwrap_err();
        assert!(reason.contains("CPython 3.15"), "{reason}");
        assert!(reason.contains("lz4 4.4.5"), "{reason}");
        assert!(reason.contains("cp315"), "{reason}");
        assert!(reason.contains("Python.h"), "{reason}");

        fs::write(include.join("Python.h"), b"/* header */\n").unwrap();
        let new_abi_headers =
            python_info_toml(15, &include, true, "cpython", &host_machine(), true);
        let reason = evaluate_python(&new_abi_headers).unwrap_err();
        assert!(reason.contains("matching Python headers"), "{reason}");
        assert!(
            reason.contains("not build the pinned dependencies from source"),
            "{reason}"
        );

        let pypy = python_info_toml(14, &include, false, "pypy", &host_machine(), true);
        assert!(evaluate_python(&pypy).unwrap_err().contains("not CPython"));
        let wrong_arch = python_info_toml(14, &include, false, "cpython", "aarch64", true);
        assert!(evaluate_python(&wrong_arch)
            .unwrap_err()
            .contains("differs from the host machine"));
        let no_venv = python_info_toml(14, &include, false, "cpython", &host_machine(), false);
        assert!(evaluate_python(&no_venv)
            .unwrap_err()
            .contains("venv/ensurepip"));
        let old = python_info_toml(9, &include, false, "cpython", &host_machine(), true);
        assert!(evaluate_python(&old).unwrap_err().contains("older than"));
        let mut mismatch = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        mismatch.soabi = "cpython-313-x86_64-linux-gnu".into();
        assert!(evaluate_python(&mismatch)
            .unwrap_err()
            .contains("does not match CPython 3.14"));
    }

    #[cfg(unix)]
    fn fake_python_file(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        let mut bytes = vec![0u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[6] = 1;
        let machine: u16 = match std::env::consts::ARCH {
            "aarch64" => 183,
            _ => 62,
        };
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        path
    }

    fn probe_stdout(info: &PythonInfo) -> String {
        serde_json::json!({
            "implementation": info.implementation,
            "major": info.major,
            "minor": info.minor,
            "patch": info.patch,
            "machine": info.machine,
            "bits": info.bits,
            "venv": info.venv_available,
            "include": info.include_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            "soabi": info.soabi,
        })
        .to_string()
    }

    fn create_venv_tree(root: &Path) {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("python"), b"\x7fELF\x02\x01\x01\x00venv").unwrap();
        fs::create_dir_all(root.join("lib/python3.14/site-packages")).unwrap();
    }

    struct ScriptedRunner {
        calls: std::cell::RefCell<Vec<AdapterCommand>>,
        handler: Box<dyn Fn(&AdapterCommand) -> crate::setup::native_link::CommandOutput>,
    }

    impl ScriptedRunner {
        fn new(
            handler: impl Fn(&AdapterCommand) -> crate::setup::native_link::CommandOutput + 'static,
        ) -> Self {
            Self {
                calls: std::cell::RefCell::new(Vec::new()),
                handler: Box::new(handler),
            }
        }
    }

    impl CommandRunner for ScriptedRunner {
        fn run(
            &self,
            command: &AdapterCommand,
        ) -> Result<crate::setup::native_link::CommandOutput, String> {
            self.calls.borrow_mut().push(command.clone());
            Ok((self.handler)(command))
        }
    }

    fn output(status: i32, stdout: &str) -> crate::setup::native_link::CommandOutput {
        crate::setup::native_link::CommandOutput {
            status,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    fn is_probe(command: &AdapterCommand) -> bool {
        command
            .args
            .last()
            .is_some_and(|arg| arg == PYTHON_PROBE_SNIPPET)
    }

    fn is_create(command: &AdapterCommand) -> bool {
        command
            .args
            .windows(2)
            .any(|pair| pair[0] == "-m" && pair[1] == "venv")
    }

    fn is_install(command: &AdapterCommand) -> bool {
        command.args.iter().any(|arg| arg == "pip")
    }

    fn is_validate(command: &AdapterCommand) -> bool {
        command
            .args
            .iter()
            .any(|arg| arg == IMPORT_SNIPPET || arg == UPSTREAM_PAYLOAD_IMPORT_SNIPPET)
    }

    #[cfg(unix)]
    #[test]
    fn a_compatible_alternative_interpreter_is_selected_when_the_primary_has_no_wheels() {
        let root = TempDir::new("alt-select");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let primary = fake_python_file(root.path(), "python3.15");
        let alternative = fake_python_file(root.path(), "python3.14");
        let primary_info = python_info_toml(15, &include, false, "cpython", &host_machine(), true);
        let alt_info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let mut probe = |path: &Path| -> Result<PythonInfo, VenvError> {
            if path == primary {
                Ok(primary_info.clone())
            } else {
                Ok(alt_info.clone())
            }
        };
        let selection = select_interpreter_with(
            &primary,
            &[primary.clone(), alternative.clone()],
            true,
            &mut probe,
        )
        .unwrap();
        assert_eq!(selection.path, alternative);
        assert!(selection.alternative_used);
        assert_eq!(selection.packages, PIP_PACKAGES);
        assert!(selection
            .primary_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("CPython 3.15")));

        let error =
            select_interpreter_with(&primary, &[alternative], false, &mut probe).unwrap_err();
        assert!(matches!(error, VenvError::UnsupportedInterpreter { .. }));
        assert!(error.to_string().contains("CPython 3.15"));
    }

    #[cfg(unix)]
    #[test]
    fn a_supported_interpreter_without_headers_uses_the_pinned_binary_wheels() {
        let root = TempDir::new("no-headers");
        let payload = fake_payload(root.path());
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                output(0, &format!("{}\n", stdout))
            } else if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
                output(0, "")
            } else {
                output(0, "")
            }
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert!(!provision.reused);
        assert_eq!(provision.python_version, "3.14");
        assert_eq!(provision.host_python, host);
        let calls = runner.calls.borrow();
        let install = calls
            .iter()
            .find(|command| is_install(command))
            .expect("pip install command");
        assert!(install.args.iter().any(|arg| arg == "--only-binary=:all:"));
        assert!(!install.args.iter().any(|arg| arg == "--upgrade"));
        for package in PIP_PACKAGES {
            assert!(install.args.iter().any(|arg| arg == package));
        }
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("Python.h is missing"), "{text}");
        assert!(text.contains("pinned binary wheels"), "{text}");
        assert!(provision.layout.is_native());
        assert!(!root.path().join("work/python-venv.new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn partial_install_failure_preserves_the_previous_venv_and_a_resume_replaces_it() {
        let root = TempDir::new("partial-install");
        let payload = fake_payload(root.path());
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let old = fake_venv(root.path());
        fs::write(old.root.join("old-marker"), b"keep").unwrap();
        let old_python = old.python.clone();
        let old_marker = old.root.join("old-marker");
        let fail_install = std::rc::Rc::new(std::cell::Cell::new(true));
        let fail_install_handler = fail_install.clone();
        let stdout_handler = stdout.clone();
        let old_python_first = old_python.clone();
        let old_marker_first = old_marker.clone();
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{}\n", stdout_handler));
            }
            if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
                return output(0, "");
            }
            if is_validate(command)
                && command.program == old_python_first
                && old_marker_first.exists()
            {
                return output(1, "");
            }
            if is_install(command) && fail_install_handler.get() {
                return output(2, "");
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let error = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(error, VenvError::PipFailed(_)), "{error:?}");
        assert_eq!(fs::read(old.root.join("old-marker")).unwrap(), b"keep");
        assert!(!root.path().join("work/python-venv.new").exists());

        fail_install.set(false);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{}\n", stdout));
            }
            if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
                return output(0, "");
            }
            if is_validate(command) && command.program == old_python && old_marker.exists() {
                return output(1, "");
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert!(!provision.reused);
        assert!(provision.layout.is_native());
        assert!(!old.root.join("old-marker").exists());
        assert!(!root.path().join("work/python-venv.new").exists());
        assert!(!root.path().join("work/python-venv.old").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_final_validation_restores_the_previous_venv() {
        let root = TempDir::new("rollback");
        let payload = fake_payload(root.path());
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let old = fake_venv(root.path());
        fs::write(old.root.join("old-marker"), b"keep").unwrap();
        let old_root = old.root.clone();
        let fail_final = std::rc::Rc::new(std::cell::Cell::new(true));
        let fail_handler = fail_final.clone();
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{}\n", stdout));
            }
            if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
                return output(0, "");
            }
            if is_validate(command) && command.program.starts_with(&old_root) {
                if old_root.join("old-marker").exists() {
                    return output(1, "");
                }
                if fail_handler.get() {
                    return output(1, "final import failed");
                }
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let error = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(error, VenvError::ValidationFailed(_)), "{error:?}");
        assert_eq!(fs::read(old.root.join("old-marker")).unwrap(), b"keep");
        assert!(!root.path().join("work/python-venv.new").exists());
        assert!(!root.path().join("work/python-venv.old").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_unsupported_primary_without_an_alternative_is_classified_and_does_not_touch_the_venv() {
        let root = TempDir::new("unsupported");
        let payload = fake_payload(root.path());
        let host = fake_python_file(root.path(), "python3.15");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(15, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                output(0, &format!("{}\n", stdout))
            } else {
                output(0, "")
            }
        });
        let mut log = Vec::new();
        let error = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: true,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(error, VenvError::UnsupportedInterpreter { .. }));
        assert!(runner.calls.borrow().iter().all(is_probe));
        assert!(error.to_string().contains("Python.h"));
        assert!(!root.path().join("work/python-venv").exists());
        assert!(!root.path().join("work/python-venv.new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_venv_provisions_with_a_compatible_alternative_interpreter() {
        let root = TempDir::new("alt-provision");
        let payload = fake_payload(root.path());
        let primary = fake_python_file(root.path(), "python3.15");
        let alternative = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let primary_info = python_info_toml(15, &include, false, "cpython", &host_machine(), true);
        let alt_info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let primary_stdout = probe_stdout(&primary_info);
        let alt_stdout = probe_stdout(&alt_info);
        let primary_for_handler = primary.clone();
        let alt_for_handler = alternative.clone();
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                if command.program == primary_for_handler {
                    return output(0, &format!("{}\n", primary_stdout));
                }
                if command.program == alt_for_handler {
                    return output(0, &format!("{}\n", alt_stdout));
                }
                return output(1, "");
            }
            if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
                return output(0, "");
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&primary),
                allow_provision: true,
                alternatives: Some(std::slice::from_ref(&alternative)),
                allow_alternatives: true,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert!(!provision.reused);
        assert_eq!(provision.host_python, alternative);
        assert_eq!(provision.python_version, "3.14");
        let calls = runner.calls.borrow();
        let create = calls
            .iter()
            .find(|command| is_create(command))
            .expect("create command");
        assert_eq!(create.program, alternative);
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("using compatible alternative"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_venv_create_failure_is_distinct_and_cleans_the_staging_tree() {
        let root = TempDir::new("create-fail");
        let payload = fake_payload(root.path());
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{}\n", stdout));
            }
            if is_create(command) {
                return output(1, "");
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let error = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(error, VenvError::CreateFailed(_)), "{error:?}");
        assert!(!root.path().join("work/python-venv.new").exists());
        assert!(!root.path().join("work/python-venv").exists());
    }
    #[cfg(unix)]
    #[test]
    fn an_interrupted_replacement_recovers_the_previous_venv_on_resume() {
        let root = TempDir::new("resume-recovery");
        let payload = fake_payload(root.path());
        let layout = fake_venv(root.path());
        fs::write(layout.root.join("previous-marker"), b"keep").unwrap();
        let backup = previous_path(&layout.root);
        fs::rename(&layout.root, &backup).unwrap();
        let runner = RecordingRunner::new(vec![0]);
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(Path::new("/usr/bin/python3")),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert!(provision.reused);
        assert_eq!(
            fs::read(layout.root.join("previous-marker")).unwrap(),
            b"keep"
        );
        assert!(!backup.exists());
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("restored the previous venv"), "{text}");
    }

    fn host_elf_machine() -> u16 {
        match std::env::consts::ARCH {
            "aarch64" => 183,
            _ => 62,
        }
    }

    fn synthetic_elf_with_glibc(version: &str, machine: u16) -> Vec<u8> {
        let dynstr = format!("\0GLIBC_{version}\0");
        let shstr = b"\0.dynstr\0.gnu.version_r\0.shstrtab\0";
        let dynstr_offset = 0x100usize;
        let verneed_offset = 0x180usize;
        let shstr_offset = 0x1c0usize;
        let shoff = 0x200usize;
        let mut bytes = vec![0u8; 0x300];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[6] = 1;
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        bytes[0x34..0x36].copy_from_slice(&64u16.to_le_bytes());
        bytes[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        bytes[0x3c..0x3e].copy_from_slice(&4u16.to_le_bytes());
        bytes[0x3e..0x40].copy_from_slice(&3u16.to_le_bytes());
        bytes[dynstr_offset..dynstr_offset + dynstr.len()].copy_from_slice(dynstr.as_bytes());
        bytes[shstr_offset..shstr_offset + shstr.len()].copy_from_slice(shstr);
        // One Verneed entry and one Vernaux entry requiring GLIBC_<version>.
        let vn = verneed_offset;
        bytes[vn..vn + 2].copy_from_slice(&1u16.to_le_bytes());
        bytes[vn + 2..vn + 4].copy_from_slice(&1u16.to_le_bytes());
        bytes[vn + 8..vn + 12].copy_from_slice(&16u32.to_le_bytes());
        let va = vn + 16;
        bytes[va + 8..va + 12].copy_from_slice(&1u32.to_le_bytes());
        // Section headers at 0x200: sh_name, sh_type, sh_offset, sh_size, sh_link.
        let write_section = |bytes: &mut Vec<u8>,
                             index: usize,
                             name: u32,
                             kind: u32,
                             offset: usize,
                             size: usize,
                             link: u32| {
            let at = shoff + index * 64;
            bytes[at..at + 4].copy_from_slice(&name.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&kind.to_le_bytes());
            bytes[at + 0x18..at + 0x20].copy_from_slice(&(offset as u64).to_le_bytes());
            bytes[at + 0x20..at + 0x28].copy_from_slice(&(size as u64).to_le_bytes());
            bytes[at + 0x28..at + 0x2c].copy_from_slice(&link.to_le_bytes());
        };
        write_section(&mut bytes, 1, 1, 3, dynstr_offset, dynstr.len(), 0);
        write_section(&mut bytes, 2, 9, 0x6fff_fffe, verneed_offset, 32, 1);
        write_section(&mut bytes, 3, 24, 3, shstr_offset, shstr.len(), 0);
        bytes
    }

    fn payload_fixture(root: &Path) -> (PathBuf, PathBuf) {
        let payload = root.join("app");
        fs::create_dir_all(payload.join("engine")).unwrap();
        fs::write(payload.join("engine").join("xc2_setup.py"), b"# payload\n").unwrap();
        let python = payload.join("tools/python/bin/python3");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        let mut elf = vec![0u8; 64];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[18..20].copy_from_slice(&host_elf_machine().to_le_bytes());
        fs::write(&python, elf).unwrap();
        fs::write(
            payload.join("tools/python/LICENSE.txt"),
            "Python Software Foundation License\n",
        )
        .unwrap();
        fs::create_dir_all(payload.join("licenses")).unwrap();
        fs::write(
            payload.join("licenses/BUNDLED_TOOLS.txt"),
            "tools/python Python 3.13 (PSF) with capstone (BSD-3), lz4 (BSD-2), zstandard (BSD-3)\n",
        )
        .unwrap();
        let source = payload.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("__init__.py"), b"").unwrap();
        let games = source.parent().unwrap().join("games/xc2ns2");
        fs::create_dir_all(&games).unwrap();
        fs::write(games.join("config.py"), b"class Config: pass\n").unwrap();
        (payload, python)
    }

    #[test]
    fn elf_glibc_requirement_reads_version_requirements_without_readelf() {
        let root = TempDir::new("glibc-elf");
        let path = root.path().join("python3");
        fs::write(&path, synthetic_elf_with_glibc("2.39", host_elf_machine())).unwrap();
        assert_eq!(
            elf_glibc_requirement(&path).unwrap().as_deref(),
            Some("2.39")
        );
        let plain = root.path().join("plain");
        fs::write(&plain, b"\x7fELF\x02\x01\x01\x00").unwrap();
        assert_eq!(elf_glibc_requirement(&plain).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn elf_glibc_requirement_parses_the_host_python_when_present() {
        let path = Path::new("/usr/bin/python3");
        if !path.is_file() || !is_elf(path) {
            return;
        }
        let required = elf_glibc_requirement(path)
            .expect("the host interpreter ELF parses")
            .expect("the host interpreter imports versioned GLIBC symbols");
        assert!(
            required
                .split('.')
                .all(|part| part.chars().all(|c| c.is_ascii_digit())),
            "{required}"
        );
    }

    #[test]
    fn nxrecomp_source_finds_the_linux_payload_site_packages() {
        let root = TempDir::new("nx-source-linux");
        let payload = root.path().join("app");
        let source = payload.join("tools/python/lib/python3.13/site-packages/nxrecomp");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("__init__.py"), b"").unwrap();
        assert_eq!(nxrecomp_source(&payload), Some(source));
    }

    #[cfg(unix)]
    #[test]
    fn a_valid_upstream_payload_interpreter_is_reused_offline_without_venv_or_pip() {
        let root = TempDir::new("payload-reuse");
        let (payload, python) = payload_fixture(root.path());
        let include = root.path().join("include");
        let info = python_info_toml(13, &include, false, "cpython", &host_machine(), false);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{stdout}\n"));
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(Path::new("/missing/host-python3.15")),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert_eq!(provision.source, VenvSource::Payload);
        assert!(provision.reused);
        assert_eq!(provision.layout.python, python);
        assert_eq!(provision.python_version, "3.13");
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2, "only probe and import validation may run");
        assert!(is_probe(&calls[0]));
        assert!(is_validate(&calls[1]));
        assert!(!calls
            .iter()
            .any(|command| is_create(command) || is_install(command)));
        let text = String::from_utf8(log).unwrap();
        assert!(
            text.contains("verified upstream payload interpreter"),
            "{text}"
        );
        assert!(
            text.contains("PSF") || text.contains("LICENSE.txt"),
            "{text}"
        );
        assert!(text.contains("offline"), "{text}");
        assert!(text.contains("GLIBC"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn payload_validation_reports_missing_licence_and_excessive_glibc_before_running() {
        let root = TempDir::new("payload-errors");
        let (payload, _python) = payload_fixture(root.path());
        fs::remove_file(payload.join("tools/python/LICENSE.txt")).unwrap();
        let runner = RecordingRunner::new(vec![0]);
        let error = verify_payload_python(&runner, &payload, &CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadLicenseMissing(_)),
            "{error:?}"
        );
        assert!(runner.calls.borrow().is_empty());

        let (payload, python) = payload_fixture(&root.path().join("glibc"));
        fs::write(
            &python,
            synthetic_elf_with_glibc("2.39", host_elf_machine()),
        )
        .unwrap();
        let runner = RecordingRunner::new(vec![0]);
        let error = verify_payload_python(&runner, &payload, &CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadGlibcTooNew { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("GLIBC_2.39"));
        assert!(runner.calls.borrow().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn payload_validation_rejects_escape_foreign_format_and_import_failure() {
        let root = TempDir::new("payload-shape");
        let outside = root.path().join("outside-python3");
        let mut elf = vec![0u8; 64];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[18..20].copy_from_slice(&host_elf_machine().to_le_bytes());
        fs::write(&outside, &elf).unwrap();
        let (payload, python) = payload_fixture(&root.path().join("escape"));
        fs::remove_file(&python).unwrap();
        std::os::unix::fs::symlink(&outside, &python).unwrap();
        let error = verify_payload_python(
            &RecordingRunner::new(vec![0]),
            &payload,
            &CancelToken::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadInvalid { .. }),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("outside the payload directory"),
            "{error}"
        );

        let (payload, python) = payload_fixture(&root.path().join("pe"));
        fs::write(&python, b"MZ\x90\x00windows").unwrap();
        let error = verify_payload_python(
            &RecordingRunner::new(vec![0]),
            &payload,
            &CancelToken::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadInvalid { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("native host ELF"), "{error}");

        let (payload, _) = payload_fixture(&root.path().join("imports"));
        let include = root.path().join("include");
        let info = python_info_toml(13, &include, false, "cpython", &host_machine(), false);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                output(0, &format!("{stdout}\n"))
            } else {
                output(3, "missing capstone")
            }
        });
        let error = verify_payload_python(&runner, &payload, &CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadImportsFailed { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("status 3"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_payload_falls_back_to_the_pinned_binary_wheel_venv() {
        let root = TempDir::new("payload-fallback");
        let (payload, _) = payload_fixture(root.path());
        fs::remove_file(payload.join("tools/python/LICENSE.txt")).unwrap();
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{stdout}\n"));
            }
            if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert_eq!(provision.source, VenvSource::Venv);
        assert!(!provision.reused);
        let calls = runner.calls.borrow();
        let install = calls.iter().find(|command| is_install(command)).unwrap();
        assert!(install.args.iter().any(|arg| arg == "--only-binary=:all:"));
        for package in PIP_PACKAGES {
            assert!(install.args.iter().any(|arg| arg == package), "{package}");
        }
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("payload interpreter was rejected"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn explicit_override_ignores_the_payload_and_replaces_a_mismatched_venv() {
        let root = TempDir::new("explicit-override");
        let (payload, _) = payload_fixture(root.path());
        let old = fake_venv(root.path());
        write_venv_source_marker(
            &old.root,
            Path::new("/usr/bin/python3.13"),
            "3.13",
            PIP_PACKAGES,
        )
        .unwrap();
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let host_for_handler = host.clone();
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{stdout}\n"));
            }
            if is_create(command) {
                assert_eq!(command.program, host_for_handler);
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: None,
                managed_payload_digest: None,
                explicit_override: true,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert_eq!(provision.source, VenvSource::Venv);
        assert!(!provision.reused);
        assert_eq!(provision.host_python, host);
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("explicit interpreter override"), "{text}");
        assert!(
            text.contains("differs from the recorded venv source"),
            "{text}"
        );
        let recorded = recorded_venv_source(&old.root).unwrap();
        assert_eq!(recorded, host);
    }

    fn managed_probe_stdout() -> String {
        serde_json::json!({
            "implementation": "cpython",
            "major": 3,
            "minor": 13,
            "patch": 18,
            "machine": host_machine(),
            "bits": 64,
            "venv": false,
            "include": "",
            "soabi": MANAGED_PAYLOAD_ABI,
        })
        .to_string()
    }

    fn managed_payload_fixture(root: &Path, glibc: &str) -> (PathBuf, String) {
        let payload = root.join("python-payload");
        let python = payload.join("tools/python/bin/python3");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(&python, synthetic_elf_with_glibc(glibc, host_elf_machine())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let license = payload.join("tools/python/LICENSE.txt");
        fs::create_dir_all(license.parent().unwrap()).unwrap();
        fs::write(&license, "Python Software Foundation License\n").unwrap();
        let nxrecomp = payload.join("tools/python/lib/python3.13/site-packages/nxrecomp");
        fs::create_dir_all(&nxrecomp).unwrap();
        fs::write(nxrecomp.join("__init__.py"), b"# nxrecomp fixture\n").unwrap();
        let games = nxrecomp.parent().unwrap().join("games/xc2ns2");
        fs::create_dir_all(&games).unwrap();
        fs::write(games.join("config.py"), b"class Config: pass\n").unwrap();
        let licenses = payload.join("licenses");
        fs::create_dir_all(&licenses).unwrap();
        fs::write(
            licenses.join("BUNDLED_TOOLS.txt"),
            "tools/python CPython 3.13.18 (PSF-2.0) with capstone (BSD-3), lz4 (BSD-2), zstandard (BSD-3), pillow (MIT-CMU), numpy (BSD-3), nxrecomp (GPL-3.0-or-later)\n",
        )
        .unwrap();
        for name in [
            "PYTHON-PSF.txt",
            "capstone-LICENSE.TXT",
            "lz4-LICENSE",
            "zstandard-LICENSE",
            "pillow-LICENSE",
            "numpy-LICENSE",
            "nxrecomp-GPL-3.0.txt",
            "NXRECOMP-PROVENANCE.txt",
            "DEPENDENCY-PROVENANCE.txt",
        ] {
            fs::write(licenses.join(name), format!("{name} fixture licence\n")).unwrap();
        }
        let mut files = Vec::new();
        for path in iter_files_for_test(&payload) {
            let rel = path
                .strip_prefix(&payload)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            files.push(serde_json::json!({
                "path": rel,
                "size": fs::metadata(&path).unwrap().len(),
                "sha256": sha256_of_file(&path).unwrap(),
                "mode": if rel.ends_with("/bin/python3") { "0755" } else { "0644" },
            }));
        }
        files.sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
        let total_bytes: u64 = files
            .iter()
            .map(|entry| entry["size"].as_u64().unwrap())
            .sum();
        let manifest = serde_json::json!({
            "schema": 1,
            "kind": "managed-python-payload",
            "version": MANAGED_PAYLOAD_VERSION,
            "platform": "linux-x86_64",
            "machine": host_machine(),
            "bits": 64,
            "abi": MANAGED_PAYLOAD_ABI,
            "glibc_ceiling": PAYLOAD_GLIBC_CEILING,
            "elf_glibc_max": glibc,
            "python": {
                "implementation": "cpython",
                "version": MANAGED_PAYLOAD_VERSION,
                "major": 3,
                "minor": 13,
                "patch": 18,
                "executable": PAYLOAD_PYTHON_RELATIVE,
                "license": PAYLOAD_LICENSE_RELATIVE,
            },
            "dependencies": [
                {"name": "capstone", "version": "5.0.9", "wheel": "capstone.whl", "wheel_sha256": "0".repeat(64), "license_file": "licenses/capstone-LICENSE.TXT"},
                {"name": "lz4", "version": "4.4.5", "wheel": "lz4.whl", "wheel_sha256": "1".repeat(64), "license_file": "licenses/lz4-LICENSE"},
                {"name": "zstandard", "version": "0.25.0", "wheel": "zstandard.whl", "wheel_sha256": "2".repeat(64), "license_file": "licenses/zstandard-LICENSE"},
                {"name": "pillow", "version": "12.3.0", "wheel": "pillow.whl", "wheel_sha256": "3".repeat(64), "license_file": "licenses/pillow-LICENSE"},
                {"name": "numpy", "version": "2.3.5", "wheel": "numpy.whl", "wheel_sha256": "4".repeat(64), "license_file": "licenses/numpy-LICENSE"},
            ],
            "required_imports": REQUIRED_IMPORTS,
            "licenses": [
                "tools/python/LICENSE.txt",
                "licenses/BUNDLED_TOOLS.txt",
                "licenses/PYTHON-PSF.txt",
                "licenses/capstone-LICENSE.TXT",
                "licenses/lz4-LICENSE",
                "licenses/zstandard-LICENSE",
                "licenses/pillow-LICENSE",
                "licenses/numpy-LICENSE",
                "licenses/nxrecomp-GPL-3.0.txt",
                "licenses/NXRECOMP-PROVENANCE.txt",
                "licenses/DEPENDENCY-PROVENANCE.txt",
            ],
            "files": files,
            "file_count": files.len(),
            "total_bytes": total_bytes,
        });
        let manifest_path = payload.join(MANAGED_PAYLOAD_MANIFEST);
        fs::write(
            &manifest_path,
            format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap()),
        )
        .unwrap();
        let digest = sha256_of_file(&manifest_path).unwrap();
        (payload, digest)
    }

    fn iter_files_for_test(root: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.is_file() {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &mut out);
        out.sort();
        out
    }

    fn managed_runner(probe_stdout: String, validate_status: i32) -> ScriptedRunner {
        ScriptedRunner::new(move |command| {
            if is_probe(command) {
                output(0, &format!("{probe_stdout}\n"))
            } else if is_validate(command) {
                output(
                    validate_status,
                    if validate_status == 0 {
                        ""
                    } else {
                        "import failed"
                    },
                )
            } else {
                output(1, "unexpected command")
            }
        })
    }

    #[cfg(unix)]
    #[test]
    fn managed_payload_verifies_the_pinned_manifest_and_runs_no_venv_or_pip() {
        let root = TempDir::new("managed-ok");
        let (payload, digest) = managed_payload_fixture(root.path(), "2.17");
        let runner = managed_runner(managed_probe_stdout(), 0);
        let mut log = Vec::new();
        let verified = verify_managed_python_payload_with(
            &runner,
            &payload,
            &CancelToken::new(),
            &mut log,
            &digest,
        )
        .unwrap()
        .expect("the managed payload is present and valid");
        assert_eq!(verified.python, payload.join("tools/python/bin/python3"));
        assert_eq!(verified.info.full_version_label(), "3.13.18");
        assert_eq!(verified.max_glibc.as_deref(), Some("2.17"));
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2, "only probe and import validation may run");
        assert!(is_probe(&calls[0]));
        assert!(calls[0].args.iter().any(|arg| arg == "-B"));
        assert!(is_validate(&calls[1]));
        assert!(calls[1].args.iter().any(|arg| arg == "-B"));
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("verified managed Python payload"), "{text}");
        assert!(text.contains("CPython 3.13.18"), "{text}");
        assert!(text.contains("offline"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_venv_uses_the_verified_managed_payload_in_place_without_a_host_interpreter() {
        let root = TempDir::new("managed-select");
        let payload = fake_payload(root.path());
        let (managed, digest) = managed_payload_fixture(root.path(), "2.17");
        let runner = managed_runner(managed_probe_stdout(), 0);
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: None,
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: Some(&managed),
                managed_payload_digest: Some(&digest),
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert_eq!(provision.source, VenvSource::ManagedPayload);
        assert!(provision.reused);
        assert_eq!(
            provision.layout.python,
            managed.join("tools/python/bin/python3")
        );
        assert_eq!(provision.python_version, "3.13.18");
        assert!(!root.path().join("work/python-venv").exists());
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2, "no venv creation or pip install may run");
        assert!(!calls
            .iter()
            .any(|command| is_create(command) || is_install(command)));
    }

    #[cfg(unix)]
    #[test]
    fn managed_payload_failures_are_classified_before_any_venv_fallback() {
        let root = TempDir::new("managed-failures");
        let (payload, digest) = managed_payload_fixture(root.path(), "2.17");
        let runner = managed_runner(managed_probe_stdout(), 0);
        let mut log = Vec::new();
        // A manifest with a different pinned digest is rejected before any process runs.
        let error = verify_managed_python_payload_with(
            &runner,
            &payload,
            &CancelToken::new(),
            &mut log,
            &"0".repeat(64),
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadInvalid { .. }),
            "{error:?}"
        );
        assert!(runner.calls.borrow().is_empty());

        // A missing manifest is a distinct payload-missing error.
        let missing_root = root.path().join("missing-manifest");
        fs::create_dir_all(&missing_root).unwrap();
        let error =
            verify_managed_python_payload(&runner, &missing_root, &CancelToken::new(), &mut log)
                .unwrap_err();
        assert!(matches!(error, VenvError::PayloadMissing(_)), "{error:?}");

        // A changed file is rejected by the manifest hash/size verification.
        fs::write(payload.join("tools/python/LICENSE.txt"), b"tampered\n").unwrap();
        let error = verify_managed_python_payload_with(
            &runner,
            &payload,
            &CancelToken::new(),
            &mut log,
            &digest,
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadInvalid { .. }),
            "{error:?}"
        );

        // An unlisted file (such as a bytecode cache) is also rejected.
        let (payload, digest) = managed_payload_fixture(&root.path().join("extra"), "2.17");
        fs::write(
            payload.join("tools/python/lib/python3.13/unlisted.pyc"),
            b"x",
        )
        .unwrap();
        let error = verify_managed_python_payload_with(
            &runner,
            &payload,
            &CancelToken::new(),
            &mut log,
            &digest,
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadInvalid { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("unlisted"), "{error}");

        // A licence removal is rejected before the payload is used.
        let (payload, digest) = managed_payload_fixture(&root.path().join("no-license"), "2.17");
        fs::remove_file(payload.join("licenses/BUNDLED_TOOLS.txt")).unwrap();
        let error = verify_managed_python_payload_with(
            &runner,
            &payload,
            &CancelToken::new(),
            &mut log,
            &digest,
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                VenvError::PayloadLicenseMissing(_) | VenvError::PayloadInvalid { .. }
            ),
            "{error:?}"
        );

        // A GLIBC requirement above the baseline is a GLIBC failure.
        let (payload, digest) = managed_payload_fixture(&root.path().join("glibc"), "2.39");
        let error = verify_managed_python_payload_with(
            &runner,
            &payload,
            &CancelToken::new(),
            &mut log,
            &digest,
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadGlibcTooNew { .. }),
            "{error:?}"
        );

        // A failed import validation is a payload import failure.
        let (payload, digest) = managed_payload_fixture(&root.path().join("imports"), "2.17");
        let failing = managed_runner(managed_probe_stdout(), 3);
        let error = verify_managed_python_payload_with(
            &failing,
            &payload,
            &CancelToken::new(),
            &mut log,
            &digest,
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::PayloadImportsFailed { .. }),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_managed_payload_falls_back_to_the_host_venv_and_preserves_an_existing_one() {
        let root = TempDir::new("managed-fallback");
        let payload = fake_payload(root.path());
        let old = fake_venv(root.path());
        fs::write(old.root.join("keep-marker"), b"keep").unwrap();
        let managed_root = root.path().join("missing-manifest");
        fs::create_dir_all(&managed_root).unwrap();
        let host = fake_python_file(root.path(), "python3.14");
        let include = root.path().join("include");
        fs::create_dir_all(&include).unwrap();
        let info = python_info_toml(14, &include, false, "cpython", &host_machine(), true);
        let stdout = probe_stdout(&info);
        let runner = ScriptedRunner::new(move |command| {
            if is_probe(command) {
                return output(0, &format!("{stdout}\n"));
            }
            if is_create(command) {
                let target = PathBuf::from(command.args.last().unwrap());
                create_venv_tree(&target);
            }
            output(0, "")
        });
        let mut log = Vec::new();
        let provision = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: Some(&host),
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: Some(&managed_root),
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();
        assert_eq!(provision.source, VenvSource::Venv);
        assert!(provision.reused);
        assert_eq!(fs::read(old.root.join("keep-marker")).unwrap(), b"keep");
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("managed Python payload"), "{text}");
        assert!(text.contains("reusing"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn no_payload_and_no_host_python_is_an_interpreter_missing_error() {
        let root = TempDir::new("managed-none");
        let payload = fake_payload(root.path());
        let runner = RecordingRunner::new(vec![0]);
        let mut log = Vec::new();
        let error = ensure_venv(
            &runner,
            &VenvOptions {
                install_root: root.path(),
                payload_root: &payload,
                host_python: None,
                allow_provision: true,
                alternatives: Some(&[]),
                allow_alternatives: false,
                use_payload: true,
                managed_payload: Some(&root.path().join("absent")),
                managed_payload_digest: None,
                explicit_override: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(
            matches!(error, VenvError::InterpreterMissing(_)),
            "{error:?}"
        );
    }
}
