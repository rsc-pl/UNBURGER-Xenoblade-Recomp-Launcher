// SPDX-License-Identifier: GPL-3.0-or-later
//! Shader-harness integration tests.
//!
//! The smoke test runs the harness built from the public `shader-harness/` sources. Set
//! `XC2_TEST_HARNESS` to the `spirv_harness` executable (or build it with
//! `shader-harness/build.sh`, which writes to the managed cache). The hermetic tests in
//! `launcher-core` cover resolution and argument contracts without any build artifact.
//!
//! Nothing here needs retail game data and nothing opens a socket.
#![cfg_attr(not(feature = "external-harness"), allow(dead_code, unused_imports))]

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::setup::{
    harness_wrapper_path, installed_harness_path, resolve_shader_harness, shader_environment,
    ShaderBackend, ShaderHarnessError, ShaderHarnessInputs,
};
use launcher_core::toolchain::{is_elf, HARNESS_EXECUTABLE};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-shader-contract-{tag}-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn unpacked_harness() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("XC2_TEST_HARNESS") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    let path = cache
        .join("xenoblade-launcher")
        .join("shader-harness")
        .join("dist")
        .join(HARNESS_EXECUTABLE);
    path.is_file().then_some(path)
}

#[test]
#[cfg(feature = "external-harness")]
fn the_real_harness_prints_usage_and_translates_a_synthetic_block() {
    let harness = unpacked_harness().unwrap_or_else(|| {
        panic!(
            "build the harness with shader-harness/build.sh or set XC2_TEST_HARNESS to the executable"
        )
    });
    assert!(is_elf(&harness), "the harness must be a native ELF");
    let help = Command::new(&harness).arg("--help").output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&help.stdout),
        String::from_utf8_lossy(&help.stderr)
    );
    assert!(text.contains("usage: spirv_harness"), "usage: {text}");
    assert!(text.contains("--batch"));
    assert!(text.contains("--no-val"));

    // Batch mode over the synthetic NVN2 fixture. The fixture is a deliberately unknown
    // instruction, so the expected outcome is `unsupported`, not a crash: rejects are not fatal
    // unless *no* shader is produced at all (build_cache.py enforces that separately).
    let blocks = repo_root().join("launcher/crates/launcher-core/tests/data/shader-synth/blocks");
    assert!(
        blocks.is_dir(),
        "the synthetic shader fixture is missing at {}",
        blocks.display()
    );
    let out = TempDir::new("batch");
    let status = Command::new(&harness)
        .arg("--batch")
        .arg(&blocks)
        .arg("--out")
        .arg(&out.0)
        .arg("--jobs")
        .arg("1")
        .arg("--no-val")
        .status()
        .unwrap();
    assert!(status.success(), "batch exited {status}");
    let results = fs::read_to_string(out.0.join("results.tsv")).unwrap();
    assert!(results.contains("4188442577fa77f2"));
    assert!(results.contains("unsupported"));
    assert!(
        !fs::read_dir(&out.0)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "spv")),
        "the synthetic block must not produce a .spv"
    );
}

#[cfg(unix)]
#[test]
fn the_explicit_proton_wrapper_runs_the_windows_exe_through_umu() {
    let root = TempDir::new("wrapper");
    let umu = root.0.join("umu-run");
    // A controlled runner: record PROTONPATH and the full argv, then exit 0.
    fs::write(
        &umu,
        "#!/bin/sh\nprintf '%s\\n' \"$PROTONPATH\" > \"$XC2_TEST_PROTONPATH\"\nprintf '%s\\n' \"$@\" > \"$XC2_TEST_ARGV\"\n",
    )
    .unwrap();
    fs::set_permissions(&umu, fs::Permissions::from_mode(0o755)).unwrap();
    let proton = root.0.join("GE-Proton10-28");
    fs::create_dir_all(&proton).unwrap();
    let exe = root.0.join("spirv_harness.exe");
    fs::write(&exe, b"MZ\x90\x00").unwrap();

    let inputs = ShaderHarnessInputs {
        windows_exe: Some(&exe),
        umu_run: Some(&umu),
        proton_path: Some(&proton),
        allow_managed_proton: true,
        ..ShaderHarnessInputs::new(&root.0)
    };
    let resolved = resolve_shader_harness(&inputs).unwrap();
    assert_eq!(resolved.backend, ShaderBackend::ManagedProton);
    assert_eq!(resolved.executable, harness_wrapper_path(&root.0));

    let protonpath = root.0.join("protonpath.txt");
    let argv = root.0.join("argv.txt");
    let status = Command::new(&resolved.executable)
        .arg("input.code.bin")
        .arg("-o")
        .arg("out.spv")
        .env("XC2_TEST_PROTONPATH", &protonpath)
        .env("XC2_TEST_ARGV", &argv)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(&protonpath).unwrap().trim(),
        proton.display().to_string()
    );
    let recorded = fs::read_to_string(&argv).unwrap();
    // The wrapper itself starts the Windows harness; build_cache passes only harness arguments.
    assert_eq!(
        recorded.lines().collect::<Vec<_>>(),
        [
            exe.display().to_string(),
            "input.code.bin".to_string(),
            "-o".to_string(),
            "out.spv".to_string()
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_native_harness_wins_and_the_environment_names_only_the_elf() {
    let root = TempDir::new("native-env");
    let native = installed_harness_path(&root.0);
    fs::create_dir_all(native.parent().unwrap()).unwrap();
    fs::write(&native, b"\x7fELF\x02\x01\x01\x00rest").unwrap();
    let exe = root.0.join("spirv_harness.exe");
    fs::write(&exe, b"MZ").unwrap();
    let umu = root.0.join("umu-run");
    fs::write(&umu, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&umu, fs::Permissions::from_mode(0o755)).unwrap();
    let proton = root.0.join("GE-Proton");
    fs::create_dir_all(&proton).unwrap();

    let inputs = ShaderHarnessInputs {
        windows_exe: Some(&exe),
        umu_run: Some(&umu),
        proton_path: Some(&proton),
        allow_managed_proton: true,
        ..ShaderHarnessInputs::new(&root.0)
    };
    let resolved = resolve_shader_harness(&inputs).unwrap();
    assert_eq!(resolved.backend, ShaderBackend::Native);
    assert_eq!(resolved.executable, native);
    let env = shader_environment(&resolved, &root.0, Some(&umu), Some(&proton), None).unwrap();
    let harness_value = env
        .iter()
        .find(|(key, _)| key == "XC2_SHADER_HARNESS")
        .map(|(_, value)| value.as_str())
        .unwrap();
    assert_eq!(harness_value, native.to_str().unwrap());
    assert!(!harness_value.ends_with(".exe"));
}

#[test]
fn a_present_non_elf_is_refused_rather_than_run() {
    let root = TempDir::new("refuse");
    let exe = root.0.join("spirv_harness.exe");
    fs::write(&exe, b"MZ\x90\x00").unwrap();
    let inputs = ShaderHarnessInputs {
        explicit_native: Some(&exe),
        ..ShaderHarnessInputs::new(&root.0)
    };
    let error = resolve_shader_harness(&inputs).unwrap_err();
    assert!(matches!(error, ShaderHarnessError::NotElf { .. }));
    assert!(error.to_string().contains("not a native Linux ELF"));
}

#[test]
fn the_adapter_builds_build_cache_with_the_selected_harness() {
    // The launcher does not spawn build_cache.py itself; the pinned upstream engine does. Assert
    // the adapter the launcher runs still passes the resolved path as `--harness` and keeps the
    // append-only `--refresh` / `--no-val` contract.
    let base = repo_root().join("runtime-native/vendor/xc2/setup/xc2_setup.py");
    assert!(
        base.is_file(),
        "the pinned reference engine is missing at {}",
        base.display()
    );
    let root = TempDir::new("adapter");
    let working = launcher_core::setup::prepare_adapter(&base, &root.0).unwrap();
    let text = fs::read_to_string(&working.working_copy).unwrap();
    assert!(text.contains("XC2_SHADER_HARNESS"));
    assert!(text.contains("--harness\", str(harness)"));
    assert!(text.contains("\"--no-val\""));
    assert!(text.contains("if need_refresh:\n            cmd.append(\"--refresh\")"));
    assert!(text.contains("def proton_wrapped(argv):"));
    assert!(text.contains("XC2_PROTON_RUNNER"));
    // The package's Windows harness is still mentioned only as the Windows fallback, never as
    // the Linux executable.
    assert!(text.contains("os.name != \"nt\""));
}
