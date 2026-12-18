// SPDX-License-Identifier: GPL-3.0-or-later
//! Shader-harness resolution on Linux.
//!
//! `build_cache.py` spawns `--harness <path>` directly. A Linux host cannot execute the package's
//! `tools/spirv_harness/spirv_harness.exe` (a Windows PE) directly; spawning it fails. For Linux
//! Setup and Play, this module decides what the launcher passes as `--harness`:
//!
//! 1. a self-contained **native Linux ELF** (`<install>/work/shader-harness/spirv_harness`, the
//!    shared tools root, or an explicit developer override), the default;
//! 2. an **explicitly selected managed-Proton fallback**: the package's `spirv_harness.exe`
//!    wrapped in a generated `umu-run` script. This is never silent; [`ShaderHarnessInputs`]
//!    carries `allow_managed_proton`, and the resolution result records `explicit_fallback`.
//!
//! On Linux, nothing here returns a `.exe` as the executable to spawn directly. The fallback
//! executable is the wrapper script, so `build_cache.py` (unchanged) only ever starts an ELF or a
//! shell script. Native Windows Setup resolves its own win-x64 harness directly.
//!
//! The same generated wrapper is the `XC2_PROTON_RUNNER` the patched upstream engine uses for
//! the headless prefill (`xc2_boot.exe --prepare-shaders`), which is also a Windows PE.

use std::fs;
use std::path::{Path, PathBuf};

use crate::setup::native_link::is_elf;
use crate::toolchain::HARNESS_EXECUTABLE;

/// How the harness will be started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderBackend {
    /// Native linux-x64 ELF, executed directly.
    Native,
    /// Windows harness under an explicit managed Proton/UMU wrapper.
    ManagedProton,
}

impl ShaderBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            ShaderBackend::Native => "native",
            ShaderBackend::ManagedProton => "managed-proton",
        }
    }
}

/// The resolved Linux harness. `executable` always names an ELF or a generated shell wrapper,
/// never a bare `.exe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderHarness {
    pub backend: ShaderBackend,
    pub executable: PathBuf,
    /// True only for an explicitly allowed managed-Proton fallback.
    pub explicit_fallback: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaderHarnessError {
    /// No native harness exists and the managed-Proton fallback was not allowed.
    NativeMissing {
        checked: Vec<PathBuf>,
    },
    /// A candidate exists but is a Windows PE / wrong format. Never used, never silently skipped.
    NotElf {
        path: PathBuf,
    },
    /// The fallback was allowed but its inputs are incomplete.
    FallbackUnavailable {
        reason: String,
    },
    Io(String),
}

impl std::fmt::Display for ShaderHarnessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShaderHarnessError::NativeMissing { checked } => write!(
                f,
                "no native Linux shader harness was found (checked {}); the Windows spirv_harness.exe is never executed directly",
                checked
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            ShaderHarnessError::NotElf { path } => write!(
                f,
                "{} is not a native Linux ELF; refusing to execute a Windows .exe directly",
                path.display()
            ),
            ShaderHarnessError::FallbackUnavailable { reason } => {
                write!(f, "managed-Proton shader fallback is unavailable: {reason}")
            }
            ShaderHarnessError::Io(message) => write!(f, "shader harness I/O: {message}"),
        }
    }
}

impl std::error::Error for ShaderHarnessError {}

#[derive(Clone, Debug)]
pub struct ShaderHarnessInputs<'a> {
    pub install_root: &'a Path,
    /// Shared tools root (`ToolchainLayout::root`), if configured.
    pub tools_root: Option<&'a Path>,
    /// Developer/CI override. Still must be an ELF.
    pub explicit_native: Option<&'a Path>,
    /// Package's `tools/spirv_harness/spirv_harness.exe`, only used by the explicit fallback.
    pub windows_exe: Option<&'a Path>,
    pub umu_run: Option<&'a Path>,
    pub proton_path: Option<&'a Path>,
    /// Advanced custom `WINEPREFIX`; `None` uses `<install>/compatdata/pfx`.
    pub custom_prefix: Option<&'a Path>,
    /// The player explicitly chose the managed Proton backend.
    pub allow_managed_proton: bool,
}

impl<'a> ShaderHarnessInputs<'a> {
    pub fn new(install_root: &'a Path) -> Self {
        Self {
            install_root,
            tools_root: None,
            explicit_native: None,
            windows_exe: None,
            umu_run: None,
            proton_path: None,
            custom_prefix: None,
            allow_managed_proton: false,
        }
    }
}

/// `<install>/work/shader-harness/spirv_harness`.
pub fn installed_harness_path(install_root: &Path) -> PathBuf {
    install_root
        .join("work")
        .join("shader-harness")
        .join(HARNESS_EXECUTABLE)
}

/// The harness a native Linux Play session may spawn for on-demand runtime block translation.
///
/// A copy under `<install>/work/shader-harness/spirv_harness` is the per-install developer
/// override and wins over the shared tools root. Otherwise that root supplies the bundle Setup
/// selected, resolved by its verified manifest identity rather than by directory name. Only a
/// native Linux ELF qualifies: the runtime passes the path to `CreateProcessA` from the game
/// process. `None` leaves the runtime's on-demand service off, so a miss is dumped for Setup.
pub fn play_ondemand_harness(tools_root: Option<&Path>, install_root: &Path) -> Option<PathBuf> {
    let override_path = installed_harness_path(install_root);
    if override_path.is_file() && is_elf(&override_path) {
        return Some(override_path);
    }
    let root = tools_root?;
    let (path, _) = crate::toolchain::ToolchainLayout::new(root).find_installed_harness()?;
    (path.is_file() && is_elf(&path)).then_some(path)
}

/// `<install>/work/shader-harness/proton-runner` (generated wrapper).
pub fn proton_runner_path(install_root: &Path) -> PathBuf {
    install_root
        .join("work")
        .join("shader-harness")
        .join("proton-runner")
}

/// Resolve the effective harness. Native is always preferred; the Proton fallback is consulted
/// only when it is explicitly allowed.
pub fn resolve(inputs: &ShaderHarnessInputs<'_>) -> Result<ShaderHarness, ShaderHarnessError> {
    let mut checked = Vec::new();
    let mut candidates = Vec::new();
    if let Some(path) = inputs.explicit_native {
        candidates.push(path.to_path_buf());
    }
    candidates.push(installed_harness_path(inputs.install_root));
    if let Some(root) = inputs.tools_root {
        if let Some((path, _)) =
            crate::toolchain::ToolchainLayout::new(root).find_installed_harness()
        {
            candidates.push(path);
        }
    }
    for candidate in candidates {
        checked.push(candidate.clone());
        if !candidate.is_file() {
            continue;
        }
        if is_elf(&candidate) {
            return Ok(ShaderHarness {
                backend: ShaderBackend::Native,
                executable: candidate.clone(),
                explicit_fallback: false,
                detail: format!("native linux-x64 harness {}", candidate.display()),
            });
        }
        // A present non-ELF candidate is a hard error: a Windows .exe must not be executed
        // directly, and silently trying the next path could hide a misconfigured install.
        return Err(ShaderHarnessError::NotElf { path: candidate });
    }

    if !inputs.allow_managed_proton {
        return Err(ShaderHarnessError::NativeMissing { checked });
    }
    let Some(umu) = inputs
        .umu_run
        .filter(|path| path.is_file())
        .map(Path::to_path_buf)
        .or_else(|| crate::toolchain::find_on_path(&["umu-run"]))
    else {
        return Err(ShaderHarnessError::FallbackUnavailable {
            reason: "umu-run was not found; install UMU or select the native harness".into(),
        });
    };
    let Some(proton) = inputs.proton_path.filter(|path| path.is_dir()) else {
        return Err(ShaderHarnessError::FallbackUnavailable {
            reason: "no GE-Proton build is selected in the Proton manager".into(),
        });
    };
    let Some(exe) = inputs.windows_exe.filter(|path| path.is_file()) else {
        return Err(ShaderHarnessError::FallbackUnavailable {
            reason: "the package has no tools/spirv_harness/spirv_harness.exe".into(),
        });
    };
    if !exe
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err(ShaderHarnessError::FallbackUnavailable {
            reason: format!("{} is not the packaged Windows harness", exe.display()),
        });
    }
    let wrapper =
        write_harness_wrapper(inputs.install_root, &umu, proton, exe, inputs.custom_prefix)?;
    Ok(ShaderHarness {
        backend: ShaderBackend::ManagedProton,
        executable: wrapper.clone(),
        explicit_fallback: true,
        detail: format!(
            "managed-Proton fallback: {} runs {} through {}",
            wrapper.display(),
            exe.display(),
            umu.display()
        ),
    })
}

/// Generated wrapper used by `build_cache.py --harness`. It is an ELF-visible shell script that
/// starts the packaged Windows harness under the explicit Proton/UMU backend; the `.exe` is
/// never the process the shader step spawns directly.
pub fn harness_wrapper_path(install_root: &Path) -> PathBuf {
    install_root
        .join("work")
        .join("shader-harness")
        .join("umu-harness")
}

fn write_harness_wrapper(
    install_root: &Path,
    umu_run: &Path,
    proton_path: &Path,
    windows_exe: &Path,
    custom_prefix: Option<&Path>,
) -> Result<PathBuf, ShaderHarnessError> {
    let path = harness_wrapper_path(install_root);
    let prefix = crate::backend::selection::prefix_path(install_root, custom_prefix);
    let compat = crate::backend::selection::compat_data_path(install_root, custom_prefix);
    let script = format!(
        "#!/bin/sh\n# Generated by the XC2 launcher. Explicit managed-Proton shader harness.\nexport GAMEID=\"${{GAMEID:-0}}\"\nexport PROTONPATH={}\nexport WINEPREFIX={}\nexport STEAM_COMPAT_DATA_PATH={}\nexec {} {} \"$@\"\n",
        shell_quote(proton_path),
        shell_quote(&prefix),
        shell_quote(&compat),
        shell_quote(umu_run),
        shell_quote(windows_exe)
    );
    write_executable_script(&path, &script)
}

/// Write the generated `umu-run` wrapper used both for the explicit harness fallback and for the
/// headless prefill. It exports the GE-Proton path and a generic GAMEID, then forwards every
/// argument to UMU. This is launcher-owned configuration under `<install>/work`, not player data.
pub fn write_proton_runner(
    install_root: &Path,
    umu_run: &Path,
    proton_path: &Path,
    custom_prefix: Option<&Path>,
) -> Result<PathBuf, ShaderHarnessError> {
    let path = proton_runner_path(install_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            ShaderHarnessError::Io(format!("could not create {}: {error}", parent.display()))
        })?;
    }
    // The prefill and the `--prepare-shaders` pipeline run through this wrapper. They must use
    // exactly the Play prefix, never UMU's global `~/Games/umu/0` default.
    let prefix = crate::backend::selection::prefix_path(install_root, custom_prefix);
    let compat = crate::backend::selection::compat_data_path(install_root, custom_prefix);
    let script = format!(
        "#!/bin/sh\n# Generated by the XC2 launcher. Explicit managed-Proton runner.\nexport GAMEID=\"${{GAMEID:-0}}\"\nexport PROTONPATH={}\nexport WINEPREFIX={}\nexport STEAM_COMPAT_DATA_PATH={}\nexec {} \"$@\"\n",
        shell_quote(proton_path),
        shell_quote(&prefix),
        shell_quote(&compat),
        shell_quote(umu_run)
    );
    write_executable_script(&path, &script)
}

fn write_executable_script(path: &Path, script: &str) -> Result<PathBuf, ShaderHarnessError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            ShaderHarnessError::Io(format!("could not create {}: {error}", parent.display()))
        })?;
    }
    fs::write(path, script).map_err(|error| {
        ShaderHarnessError::Io(format!("could not write {}: {error}", path.display()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)
            .map_err(|error| ShaderHarnessError::Io(error.to_string()))?
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)
            .map_err(|error| ShaderHarnessError::Io(error.to_string()))?;
    }
    Ok(path.to_path_buf())
}

fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The environment the upstream engine needs for the `shaders` step. Both variables are only
/// added when they are actually resolved; an absent value lets the patched engine fail with a
/// clear message instead of guessing.
pub fn shader_environment(
    harness: &ShaderHarness,
    install_root: &Path,
    umu_run: Option<&Path>,
    proton_path: Option<&Path>,
    custom_prefix: Option<&Path>,
) -> Result<Vec<(String, String)>, ShaderHarnessError> {
    let mut env = vec![(
        "XC2_SHADER_HARNESS".to_string(),
        harness.executable.to_string_lossy().into_owned(),
    )];
    if let Some(proton) = proton_path.filter(|path| path.is_dir()) {
        let umu = umu_run
            .filter(|path| path.is_file())
            .map(Path::to_path_buf)
            .or_else(|| crate::toolchain::find_on_path(&["umu-run"]));
        if let Some(umu) = umu {
            let wrapper = write_proton_runner(install_root, &umu, proton, custom_prefix)?;
            env.push((
                "XC2_PROTON_RUNNER".to_string(),
                wrapper.to_string_lossy().into_owned(),
            ));
        }
    }
    Ok(env)
}

/// Host-tool preflight decision for the shaders step. The prefill is a separate requirement: the
/// archive translation can succeed and the step still fail if no headless Proton run is possible
/// (upstream `prefilled` is required).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderPreflight {
    pub backend: Option<ShaderBackend>,
    pub shader_ok: bool,
    pub prefill_ok: bool,
    pub detail: String,
}

pub fn preflight(
    harness: &Result<ShaderHarness, ShaderHarnessError>,
    prefill_runner: Option<&Path>,
) -> ShaderPreflight {
    match harness {
        Ok(resolved) => {
            let prefill_ok = prefill_runner.is_some();
            ShaderPreflight {
                backend: Some(resolved.backend),
                shader_ok: true,
                prefill_ok,
                detail: if prefill_ok {
                    format!(
                        "{} harness; headless prefill runs through the explicit Proton runner",
                        resolved.backend.as_str()
                    )
                } else {
                    format!(
                        "{} harness; headless prefill is gated: no explicit Proton runner (UMU + GE-Proton) was selected",
                        resolved.backend.as_str()
                    )
                },
            }
        }
        Err(error) => ShaderPreflight {
            backend: None,
            shader_ok: false,
            prefill_ok: false,
            detail: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolchain::HARNESS_VERSION;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-shader-{tag}-{}-{}",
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

    fn elf(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"\x7fELF\x02\x01\x01\x00").unwrap();
    }

    // [nvn] ondemand: Play only hands the runtime a harness it can start. The installed native ELF
    // qualifies; a wrapper or the packaged .exe never does, because the runtime passes the path to
    // CreateProcessA from the game process.
    #[test]
    fn play_ondemand_harness_is_the_installed_elf_only() {
        let root = TempDir::new("ondemand");
        assert_eq!(play_ondemand_harness(None, &root.0), None);
        fs::create_dir_all(root.0.join("work/shader-harness")).unwrap();
        fs::write(
            root.0.join("work/shader-harness/umu-harness"),
            b"#!/bin/sh\n",
        )
        .unwrap();
        assert_eq!(
            play_ondemand_harness(None, &root.0),
            None,
            "a script is not spawnable"
        );
        let native = installed_harness_path(&root.0);
        fs::write(&native, b"MZ").unwrap();
        assert_eq!(
            play_ondemand_harness(None, &root.0),
            None,
            "a PE is not spawnable"
        );
        elf(&native);
        assert_eq!(
            play_ondemand_harness(None, &root.0),
            Some(native.clone()),
            "an install copy is the explicit developer override"
        );

        // The install copy is the explicit developer override, so it wins over the shared tools
        // root in Play exactly as it does in Setup. Without it the verified bundle from the tools
        // root is used.
        let tools = TempDir::new("ondemand-tools");
        let pinned = tools
            .0
            .join("harness")
            .join(HARNESS_VERSION)
            .join(HARNESS_EXECUTABLE);
        elf(&pinned);
        assert_eq!(
            play_ondemand_harness(Some(&tools.0), &root.0),
            Some(native.clone())
        );
        fs::remove_file(&native).unwrap();
        assert_eq!(play_ondemand_harness(Some(&tools.0), &root.0), Some(pinned));
    }

    #[test]
    fn native_is_preferred_even_when_the_fallback_is_allowed() {
        let root = TempDir::new("native");
        let native = root.0.join("work/shader-harness/spirv_harness");
        elf(&native);
        let umu = root.0.join("umu-run");
        elf(&umu);
        let proton = root.0.join("GE-Proton");
        fs::create_dir_all(&proton).unwrap();
        let exe = root.0.join("spirv_harness.exe");
        fs::write(&exe, b"MZ").unwrap();
        let inputs = ShaderHarnessInputs {
            tools_root: None,
            explicit_native: None,
            windows_exe: Some(&exe),
            umu_run: Some(&umu),
            proton_path: Some(&proton),
            allow_managed_proton: true,
            ..ShaderHarnessInputs::new(&root.0)
        };
        let resolved = resolve(&inputs).unwrap();
        assert_eq!(resolved.backend, ShaderBackend::Native);
        assert!(!resolved.explicit_fallback);
        assert_eq!(resolved.executable, native);
    }

    #[test]
    fn an_explicit_native_override_keeps_precedence_over_install_and_tools_bundles() {
        let root = TempDir::new("explicit");
        let explicit = root.0.join("explicit/spirv_harness");
        elf(&explicit);
        let installed = installed_harness_path(&root.0);
        elf(&installed);
        let tools = TempDir::new("explicit-tools");
        let pinned = tools
            .0
            .join("harness")
            .join(HARNESS_VERSION)
            .join(HARNESS_EXECUTABLE);
        elf(&pinned);
        let inputs = ShaderHarnessInputs {
            tools_root: Some(&tools.0),
            explicit_native: Some(&explicit),
            ..ShaderHarnessInputs::new(&root.0)
        };
        let resolved = resolve(&inputs).unwrap();
        assert_eq!(resolved.backend, ShaderBackend::Native);
        assert_eq!(resolved.executable, explicit);
    }

    #[test]
    fn a_windows_exe_is_never_returned_as_the_executable() {
        let root = TempDir::new("pe");
        let exe = root.0.join("spirv_harness.exe");
        fs::write(&exe, b"MZ").unwrap();
        let inputs = ShaderHarnessInputs {
            explicit_native: Some(&exe),
            ..ShaderHarnessInputs::new(&root.0)
        };
        let error = resolve(&inputs).unwrap_err();
        assert!(matches!(error, ShaderHarnessError::NotElf { .. }));
        assert!(error.to_string().contains("not a native Linux ELF"));
    }

    #[test]
    fn fallback_is_only_used_when_explicit_and_complete() {
        let root = TempDir::new("fallback");
        let umu = root.0.join("umu-run");
        elf(&umu);
        let proton = root.0.join("GE-Proton");
        fs::create_dir_all(&proton).unwrap();
        let exe = root.0.join("spirv_harness.exe");
        fs::write(&exe, b"MZ").unwrap();
        let base = ShaderHarnessInputs {
            windows_exe: Some(&exe),
            umu_run: Some(&umu),
            proton_path: Some(&proton),
            allow_managed_proton: false,
            ..ShaderHarnessInputs::new(&root.0)
        };
        assert!(matches!(
            resolve(&base).unwrap_err(),
            ShaderHarnessError::NativeMissing { .. }
        ));
        let explicit = ShaderHarnessInputs {
            allow_managed_proton: true,
            ..base
        };
        let resolved = resolve(&explicit).unwrap();
        assert_eq!(resolved.backend, ShaderBackend::ManagedProton);
        assert!(resolved.explicit_fallback);
        assert_eq!(resolved.executable, harness_wrapper_path(&root.0));
        let script = fs::read_to_string(&resolved.executable).unwrap();
        assert!(script.contains("PROTONPATH="));
        assert!(script.contains(&proton.display().to_string()));
        // The wrapper starts the packaged .exe itself: build_cache passes only harness arguments.
        assert!(script.contains(&exe.display().to_string()));
        assert!(script.contains("exec "));
    }

    #[test]
    fn the_prefill_runner_exports_the_same_per_install_prefix_as_play() {
        let root = TempDir::new("prefill-prefix");
        let umu = root.0.join("umu-run");
        elf(&umu);
        let proton = root.0.join("GE-Proton");
        fs::create_dir_all(&proton).unwrap();
        let runner = write_proton_runner(&root.0, &umu, &proton, None).unwrap();
        let script = fs::read_to_string(runner).unwrap();
        let prefix = crate::backend::selection::prefix_path(&root.0, None);
        let compat = crate::backend::selection::compat_data_path(&root.0, None);
        assert_eq!(prefix, root.0.join("compatdata").join("pfx"));
        assert!(script.contains(&format!("WINEPREFIX='{}'", prefix.display())));
        assert!(script.contains(&format!("STEAM_COMPAT_DATA_PATH='{}'", compat.display())));
        assert!(script.contains(&format!("PROTONPATH='{}'", proton.display())));
        assert!(!script.contains("Games/umu"));

        // The Advanced custom prefix is threaded through the prefill too.
        let custom = root.0.join("custom").join("pfx");
        let custom_runner =
            write_proton_runner(&root.0, &umu, &proton, Some(custom.as_path())).unwrap();
        let custom_script = fs::read_to_string(custom_runner).unwrap();
        assert!(custom_script.contains(&format!("WINEPREFIX='{}'", custom.display())));
        assert!(custom_script.contains(&format!(
            "STEAM_COMPAT_DATA_PATH='{}'",
            root.0.join("custom").display()
        )));
    }

    #[test]
    fn preflight_marks_the_prefill_gated_without_a_runner() {
        let root = TempDir::new("preflight");
        let native = root.0.join("work/shader-harness/spirv_harness");
        elf(&native);
        let resolved = resolve(&ShaderHarnessInputs::new(&root.0));
        let first = preflight(&resolved, None);
        assert!(first.shader_ok);
        assert!(!first.prefill_ok);
        assert!(first.detail.contains("gated"));
        let runner = root.0.join("runner");
        elf(&runner);
        let second = preflight(&resolved, Some(&runner));
        assert!(second.prefill_ok);
    }

    #[test]
    fn shader_environment_sets_the_harness_and_optional_runner() {
        let root = TempDir::new("env");
        let native = root.0.join("work/shader-harness/spirv_harness");
        elf(&native);
        let resolved = resolve(&ShaderHarnessInputs::new(&root.0)).unwrap();
        let umu = root.0.join("umu-run");
        elf(&umu);
        let proton = root.0.join("GE-Proton");
        fs::create_dir_all(&proton).unwrap();
        let env = shader_environment(&resolved, &root.0, Some(&umu), Some(&proton), None).unwrap();
        assert!(env
            .iter()
            .any(|(k, v)| k == "XC2_SHADER_HARNESS" && v.ends_with("spirv_harness")));
        assert!(env.iter().any(|(k, _)| k == "XC2_PROTON_RUNNER"));
        let env = shader_environment(&resolved, &root.0, None, None, None).unwrap();
        assert!(!env.iter().any(|(k, _)| k == "XC2_PROTON_RUNNER"));
    }
}
