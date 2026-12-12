// SPDX-License-Identifier: GPL-3.0-or-later
//! Managed native Python venv for the upstream setup engine.
//!
//! The v0.3.6 release package ships a Windows embedded interpreter at
//! `<payload>/tools/python/python.exe`. Upstream `resolve_python()` returned that file first, so a
//! native Linux run tried to execute a PE and the doctor died with `Permission denied` before it
//! could inspect the dump. The launcher must not rely on that interpreter:
//!
//! * it creates one venv at `<install>/work/python-venv` with the host `python3`;
//! * it installs `capstone`, `lz4` and `zstandard` there (no `sudo`, no
//!   `--break-system-packages`, no system site-packages);
//! * it exposes the **pure-Python** `nxrecomp` package that travels inside the payload through a
//!   `.pth` file; `nxrecomp` is not a PyPI dependency and is never downloaded blindly;
//! * it exposes the package's sibling `games/` directory too: `nxrecomp.config.load_game()` resolves
//!   `<nxrecomp package parent>/games/<name>/config.py`, so linking the package alone leaves
//!   `games/xc2ns2/config.py` missing and the lifter dies with `FileNotFoundError`;
//! * it validates `import capstone, lz4.block, zstandard, nxrecomp` before the doctor proceeds.
//!
//! The venv is the interpreter exported as `XC2_PYTHON` to every package-mode engine invocation.
//! The stacked `python-resolve.patch` makes the upstream script prefer it and never execute the
//! bundled PE on Linux. Checkout mode keeps the host interpreter (it has no bundled PE).
//!
//! `cargo test` never runs pip: [`command_plan`] is a pure argv/path builder, and the orchestrator
//! only calls [`ensure_venv`] when `SetupRunOptions::managed_venv` is true (production default,
//! disabled by hermetic tests).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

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

/// PyPI packages the lifter imports. `nxrecomp` is deliberately absent: it is source that ships
/// with the payload, not a published wheel.
pub const PIP_PACKAGES: &[&str] = &["capstone", "lz4", "zstandard"];

/// Modules the doctor and lift steps must be able to import from the managed venv.
pub const REQUIRED_IMPORTS: &[&str] = &["capstone", "lz4.block", "zstandard", "nxrecomp"];

/// The import expression used by the validation command and by the upstream package doctor.
pub const IMPORT_SNIPPET: &str = "import capstone, lz4.block, zstandard, nxrecomp";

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
    AdapterCommand {
        program,
        args,
        cwd,
        env: Vec::new(),
    }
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
            "-m".into(),
            "venv".into(),
            "--clear".into(),
            layout.root.to_string_lossy().into_owned(),
        ],
        install_root,
    );
    let mut install_args = vec![
        "-m".into(),
        "pip".into(),
        "install".into(),
        "--disable-pip-version-check".into(),
        "--no-input".into(),
        "--upgrade".into(),
    ];
    install_args.extend(PIP_PACKAGES.iter().map(|name| (*name).to_string()));
    let install = command(layout.python.clone(), install_args, layout.root.clone());
    let validate = command(
        layout.python.clone(),
        vec!["-c".into(), IMPORT_SNIPPET.into()],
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
    [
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
    ]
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
        return Err(VenvError::Io(
            "the managed venv nxrecomp links need Unix symlinks".into(),
        ));
    }
    Ok(())
}

/// Inputs for [`ensure_venv`]. `host_python` is the native interpreter found by the doctor.
#[derive(Clone, Debug)]
pub struct VenvOptions<'a> {
    pub install_root: &'a Path,
    /// The payload root (`<install>/app` in a package) that carries the pure-Python `nxrecomp`.
    pub payload_root: &'a Path,
    pub host_python: &'a Path,
    /// False makes a missing venv a hard error instead of invoking `python -m venv`/pip. The
    /// orchestrator sets this from `SetupRunOptions::managed_venv`; hermetic tests disable it.
    pub allow_provision: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenvProvision {
    pub layout: VenvLayout,
    pub reused: bool,
    pub nxrecomp: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VenvError {
    /// The configured host interpreter is not a native ELF executable.
    NotNative {
        path: PathBuf,
    },
    ProvisioningDisabled,
    CreateFailed(String),
    PipFailed(String),
    ValidationFailed(String),
    MissingSitePackages(PathBuf),
    /// The payload's `nxrecomp` package has no sibling `games/` directory, so
    /// `nxrecomp.config.load_game('xc2ns2')` would resolve a path that does not exist.
    MissingGameConfig(PathBuf),
    Io(String),
}

impl std::fmt::Display for VenvError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VenvError::NotNative { path } => write!(
                formatter,
                "{} is not a native Linux ELF interpreter; a Windows python.exe cannot host the managed venv",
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
                "could not install capstone/lz4/zstandard into the managed Python venv: {detail}"
            ),
            VenvError::ValidationFailed(detail) => write!(
                formatter,
                "the managed Python venv cannot import capstone/lz4.block/zstandard/nxrecomp: {detail}"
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

fn run(
    runner: &dyn CommandRunner,
    command: &AdapterCommand,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<i32, VenvError> {
    let _ = writeln!(log, "$ {}", command.display_line());
    let output = runner
        .run_cancellable(command, cancel, log)
        .map_err(VenvError::Io)?;
    Ok(output.status)
}

/// Reuse a valid managed venv, otherwise create one with the host interpreter and pip-install the
/// three wheels. The `nxrecomp` path is repaired on every call so an install moved or a payload
/// updated cannot leave a stale `.pth`.
pub fn ensure_venv(
    runner: &dyn CommandRunner,
    options: &VenvOptions<'_>,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<VenvProvision, VenvError> {
    let layout = VenvLayout::for_install(options.install_root);
    let plan = command_plan(&layout, options.host_python);

    if layout.is_native() {
        match configure_nxrecomp(&layout, options.payload_root) {
            Ok(nxrecomp) => {
                let status = run(runner, &plan.validate, cancel, log)?;
                if status == 0 {
                    let _ = writeln!(
                        log,
                        "venv: reusing {} (capstone/lz4/zstandard/nxrecomp importable)",
                        layout.python.display()
                    );
                    return Ok(VenvProvision {
                        layout,
                        reused: true,
                        nxrecomp,
                    });
                }
                let _ = writeln!(
                    log,
                    "venv: {} failed validation (status {status}); recreating it",
                    layout.python.display()
                );
            }
            // A missing games/ directory is a payload defect, not a stale venv: recreating the
            // venv would only spend a pip install before failing at the same check.
            Err(error @ VenvError::MissingGameConfig(_)) => return Err(error),
            Err(error) => {
                let _ = writeln!(log, "venv: {error}; recreating it");
            }
        }
    }

    if !options.allow_provision {
        return Err(VenvError::ProvisioningDisabled);
    }
    if !options.host_python.is_file() || !is_elf(options.host_python) {
        return Err(VenvError::NotNative {
            path: options.host_python.to_path_buf(),
        });
    }
    if let Some(parent) = layout.root.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            VenvError::Io(format!("could not create {}: {error}", parent.display()))
        })?;
    }

    let status = run(runner, &plan.create, cancel, log)?;
    if status != 0 {
        return Err(VenvError::CreateFailed(format!(
            "{} -m venv exited with status {status}",
            options.host_python.display()
        )));
    }

    let nxrecomp = configure_nxrecomp(&layout, options.payload_root)?;
    let status = run(runner, &plan.install, cancel, log)?;
    if status != 0 {
        return Err(VenvError::PipFailed(format!(
            "pip install exited with status {status}"
        )));
    }
    let status = run(runner, &plan.validate, cancel, log)?;
    if status != 0 {
        return Err(VenvError::ValidationFailed(format!(
            "validation exited with status {status}"
        )));
    }
    let _ = writeln!(
        log,
        "venv: provisioned {} (managed, no system site-packages)",
        layout.python.display()
    );
    Ok(VenvProvision {
        layout,
        reused: false,
        nxrecomp,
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
            assert!(plan.install.args.iter().any(|arg| arg == package));
        }
        assert!(!plan
            .install
            .args
            .iter()
            .any(|arg| arg == "--break-system-packages"));
        assert_eq!(plan.validate.program, layout.python);
        assert_eq!(plan.validate.args[0], "-c");
        assert_eq!(plan.validate.args[1], IMPORT_SNIPPET);
        assert!(plan.validate.args[1].contains("nxrecomp"));
        assert!(plan.create.env.is_empty());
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
                host_python: Path::new("/usr/bin/python3"),
                allow_provision: true,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap();

        assert!(provision.reused);
        assert_eq!(provision.layout.python, layout.python);
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1, "only the import check may run");
        assert_eq!(calls[0].args, vec!["-c".to_string(), IMPORT_SNIPPET.into()]);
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
                host_python: Path::new("/usr/bin/python3"),
                allow_provision: false,
            },
            &CancelToken::new(),
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(error, VenvError::ProvisioningDisabled));
        // Hermetic: no process was started, so `cargo test` cannot invoke pip.
        assert!(runner.calls.borrow().is_empty());
    }
}
