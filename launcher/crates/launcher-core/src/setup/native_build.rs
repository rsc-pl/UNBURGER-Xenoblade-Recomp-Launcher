// SPDX-License-Identifier: GPL-3.0-or-later
//! Native ELF build/link integration.
//!
//! The Windows target links `xc2_boot.exe` with the pinned Zig adapter. The native target links
//! one monolithic `xc2_boot` ELF from the same `build/lift/<module>` C++ plus the shared
//! `runtime-native` runtime. This module is the Rust side of that contract:
//!
//! * [`probe_native_build`] verifies the host, the native build script and a reusable lift
//!   **before** a process is started.
//! * [`native_build_command`] builds the explicit `bash <script>` command. The script is the
//!   repository's `runtime-native/targets/xc2ns2/native/build_native_boot.sh`; it reads the
//!   player's install root through `XC2_INSTALL` and writes only `xc2_boot`, `build/native/` and
//!   `work/native/`.
//! * [`write_native_manifest`] recomputes the lift fingerprints and refuses to write unless they
//!   equal the shared legacy `build/install-manifest.json` `lift` entry. It then writes
//!   `<install>/build/native/install-manifest.json` with a string `link`, the native ABI
//!   signature (NXRECOMP_ABI_VERSION + the `nxrecomp` headers), the stub hash and the ELF
//!   identity. No PE export table is read and no `runtime_dlls` key is fabricated.
//!
//! The lift itself stays shared and read-only: this module never copies or rewrites
//! `build/lift/<module>`, never writes `build/exefs-patched`, and never deletes a shader. It
//! reads the patch-state document only to resolve which ExeFS tree the lift consumed; see
//! [`super::exefs_input`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::native_artifacts::{
    file_fingerprint, hash_named_files, lift_inputs_hash, sha256_of_file, LiftInputs, MODULES,
};
use super::native_link::{AdapterCommand, CommandOutput, CommandRunner};
use super::CancelToken;

/// The native executable at the install root. Never a `.exe`.
pub const NATIVE_EXECUTABLE: &str = "xc2_boot";
/// The isolated native manifest.
pub const NATIVE_MANIFEST_REL: &str = "build/native/install-manifest.json";
/// CPU variant the native build uses (`-mcx16`, no `-march=native`, no `+fma`).
pub const NATIVE_CPU_VARIANT: &str = "x86_64+cx16";
/// Relative path of the executed build script inside the launcher source tree.
pub const NATIVE_BUILD_SCRIPT_REL: &str =
    "runtime-native/targets/xc2ns2/native/build_native_boot.sh";
/// The maintained upstream nav-overlay patch the XC2 build script applies. Its result
/// (`xc2_nav_overlay.cpp`) is compiled into the ELF, so the patch participates in the link
/// fingerprint exactly as the standalone `write_native_manifest.py` records it.
pub const NATIVE_NAV_PATCH_REL: &str =
    "targets/xc2ns2/native/patches/xc2_nav_overlay-ui-language.diff";

/// The shared runtime archives `build_native_boot.sh` links into `xc2_boot`, in its own order.
/// The names are the script's `RUNTIME_ARCHIVES`; the directory is [`native_runtime_build_dir`].
pub const NATIVE_RUNTIME_ARCHIVES: [&str; 8] = [
    "libnxrt_gfx.a",
    "libnxrt.a",
    "libnxrt_imgui.a",
    "libnxrt_volk.a",
    "libnxrt_tiling.a",
    "libnxrt_astc2bc7.a",
    "libnxrt_zstd.a",
    "_deps/sdl3-build/libSDL3.a",
];

/// The upstream translation units the XC2 build script compiles into the boot (`boot_sources`).
/// The four game-half sources of the enhancement groups are part of the same set: the boot
/// includes their headers and calls into them, so a source missing from this list is silently
/// absent from the ELF and the feature disappears without a link error. The nav overlay is the
/// generated copy of `xc2_nav_overlay.cpp`; the maintained patch that produces it is hashed
/// separately under `target/patches`.
pub const NATIVE_BOOT_UPSTREAM_SOURCES: [&str; 17] = [
    "xc2_boot.cpp",
    "x2_opus301.cpp",
    "x2_audio301.cpp",
    "xc2_nav_overlay.cpp",
    "xc2_nav_mesh.cpp",
    "xc2_party_overlay.cpp",
    "xc2_party_switch.cpp",
    "xc2_prompts.cpp",
    "xc2_game_state.cpp",
    "xc2_gfx_enhance.cpp",
    "xc2_toon_grad.cpp",
    "xc2_wardrobe.cpp",
    "voice/xc2_voice_db.cpp",
    "voice/xc2_voice_director.cpp",
    "voice/xc2_voice_hooks.cpp",
    "voice/xc2_voice_overlay.cpp",
    "voice/xc2_voice_renderer.cpp",
];

/// The fixed files beside the script that decide the produced ELF: the script itself carries the
/// compiler flags, the include paths, the defines and the archive list; the Windows shim and the
/// int64 compatibility header are force-included; `boot_compat.cpp` is the XC2 Linux adapter.
const NATIVE_BOOT_TARGET_FILES: [&str; 4] = [
    "build_native_boot.sh",
    "msvc_int64_compat.h",
    "boot_compat.cpp",
    "windows_shim/windows.h",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeBuildReason {
    UnsupportedHost,
    MissingScript,
    IncompleteLift,
    MissingPatchedExefs,
    MissingWindowsLift,
    Io,
}

impl NativeBuildReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            NativeBuildReason::UnsupportedHost => "UnsupportedHost",
            NativeBuildReason::MissingScript => "MissingScript",
            NativeBuildReason::IncompleteLift => "IncompleteLift",
            NativeBuildReason::MissingPatchedExefs => "MissingPatchedExefs",
            NativeBuildReason::MissingWindowsLift => "MissingWindowsLift",
            NativeBuildReason::Io => "Io",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeBuildCapability {
    pub available: bool,
    pub reason: Option<NativeBuildReason>,
    pub detail: String,
    pub script: Option<PathBuf>,
}

impl NativeBuildCapability {
    pub(crate) fn unavailable(reason: NativeBuildReason, detail: impl Into<String>) -> Self {
        Self {
            available: false,
            reason: Some(reason),
            detail: detail.into(),
            script: None,
        }
    }

    pub(crate) fn available(script: PathBuf) -> Self {
        Self {
            available: true,
            reason: None,
            detail: format!(
                "native ELF build script and a reusable lift were found ({})",
                script.display()
            ),
            script: Some(script),
        }
    }
}

/// Resolve the build script from an explicit path, the repository root, the launcher's working
/// directory or the source closure a packaged launcher carries beside its executable
/// (`usr/share/xenoblade-launcher/runtime-native`). `None` means the native build cannot be
/// started; no Windows fallback is attempted.
pub fn resolve_build_script(explicit: Option<&Path>, repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_path_buf());
    }
    let mut roots = Vec::new();
    if let Some(root) = repo_root {
        roots.push(root.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.extend(packaged_runtime_roots(parent));
            roots.push(parent.to_path_buf());
        }
    }
    for root in roots {
        for ancestor in root.ancestors() {
            let candidate = ancestor.join(NATIVE_BUILD_SCRIPT_REL);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Source-closure roots a packaged launcher carries next to its executable. An AppImage mounts
/// the launcher at `<root>/usr/bin/xenoblade-launcher` and the runtime sources at
/// `<root>/usr/share/xenoblade-launcher/runtime-native`; the legacy directory name is accepted
/// for an older install. The returned paths are only candidates; the caller checks the script.
pub(crate) fn packaged_runtime_roots(exe_dir: &Path) -> Vec<PathBuf> {
    let share = exe_dir.join("..").join("share");
    ["xenoblade-launcher", "xc2-launcher"]
        .iter()
        .map(|name| share.join(name))
        .filter(|path| path.is_dir())
        .collect()
}

/// Derive the `runtime-native` source root from the build script location the same way Setup
/// does: `<root>/runtime-native/targets/xc2ns2/native/build_native_boot.sh` belongs to
/// `<root>/runtime-native`.
pub fn runtime_native_root_for_script(script: &Path) -> Option<PathBuf> {
    script
        .ancestors()
        .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("runtime-native"))
        .map(Path::to_path_buf)
}

/// Resolve the `runtime-native` source root used for the last native build. The resolution order
/// matches Setup: `XC2_NATIVE_BUILD_SCRIPT` when set, else the repository, working directory or
/// packaged launcher source closure. The runtime reads `XC2_RUNTIME_NATIVE_DIR` to find
/// `tools/pbr` when no launcher environment is inherited from the AppImage mount.
pub fn resolve_runtime_native_root() -> Option<PathBuf> {
    let explicit = std::env::var_os("XC2_NATIVE_BUILD_SCRIPT").map(PathBuf::from);
    let script = resolve_build_script(explicit.as_deref(), None)?;
    runtime_native_root_for_script(&script)
}

/// Probe the real prerequisites, in the order the player sees them: host, script, lift,
/// resolved ExeFS input and the shared legacy lift entry.
pub fn probe_native_build(
    host_is_linux: bool,
    install_root: &Path,
    script: Option<&Path>,
) -> NativeBuildCapability {
    if !host_is_linux {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::UnsupportedHost,
            "the native ELF build only runs on a Linux host",
        );
    }
    let Some(script) = script else {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingScript,
            "the launcher could not find runtime-native/targets/xc2ns2/native/build_native_boot.sh; the native ELF target needs the launcher source tree",
        );
    };
    if !script.is_file() {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingScript,
            format!("native build script {} does not exist", script.display()),
        );
    }
    if !super::cache::lift_is_reusable(install_root) {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::IncompleteLift,
            "build/lift is incomplete or build/install-manifest.json has no `lift` entry; finish the lift step before the native link",
        );
    }
    if let Err(detail) = super::exefs_input::resolve(install_root) {
        return NativeBuildCapability::unavailable(NativeBuildReason::MissingPatchedExefs, detail);
    }
    if windows_lift(install_root).is_err() {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingWindowsLift,
            "build/install-manifest.json has no non-empty `lift` object to prove the native archives were compiled from the same inputs",
        );
    }
    NativeBuildCapability::available(script.to_path_buf())
}

/// Append the resolved launcher interpreter under the title-specific `*_PYTHON` key. The native
/// build scripts read that variable instead of falling back to
/// `<install>/work/python-venv/bin/python`. Empty paths are not exported.
pub(crate) fn append_native_python_env(env: &mut Vec<(String, String)>, key: &str, python: &Path) {
    if !python.as_os_str().is_empty() {
        env.push((key.to_string(), python.to_string_lossy().into_owned()));
    }
}

/// The explicit build command. `XC2_INSTALL` is the install root, `XC2_EXEFS` names the exact
/// ExeFS tree the lift consumed, so the script cannot fall back to a stale staging copy, and
/// `XC2_PYTHON` names the resolved launcher interpreter. The script derives its runtime/upstream
/// paths from its own location. No shell string is constructed.
pub(crate) fn append_native_job_env(env: &mut Vec<(String, String)>, jobs: u32) {
    if jobs > 0 {
        let count = jobs.max(1).to_string();
        env.push(("NXRT_LIFT_JOBS".to_string(), count.clone()));
        env.push(("NXRT_BUILD_JOBS".to_string(), count));
    }
}

pub fn native_build_command(
    script: &Path,
    install_root: &Path,
    python: &Path,
    jobs: u32,
) -> Result<AdapterCommand, String> {
    let input = super::exefs_input::resolve(install_root)?;
    let mut env = vec![
        (
            "XC2_INSTALL".to_string(),
            install_root.to_string_lossy().into_owned(),
        ),
        (
            "XC2_EXEFS".to_string(),
            input.path.to_string_lossy().into_owned(),
        ),
    ];
    append_native_python_env(&mut env, "XC2_PYTHON", python);
    append_native_job_env(&mut env, jobs);
    if let Some(pair) = crate::setup::native_runtime::runtime_build_env() {
        env.push(pair);
    }
    env.extend(crate::setup::host_env::HostEnvironment::build_env_pairs());
    Ok(AdapterCommand {
        program: PathBuf::from("bash"),
        args: vec![script.to_string_lossy().into_owned()],
        cwd: install_root.to_path_buf(),
        env,
    })
}

/// Run the native build through the shared process boundary and log both streams.
pub fn run_native_build(
    runner: &dyn CommandRunner,
    command: &AdapterCommand,
    cancel: &CancelToken,
    log: &mut dyn std::io::Write,
) -> Result<CommandOutput, String> {
    writeln!(log, "$ {}", command.display_line()).map_err(|error| error.to_string())?;
    let output = runner.run_cancellable(command, cancel, log)?;
    if output.status != 0 {
        return Err(format!(
            "native ELF build exited with status {}; see the setup log",
            output.status
        ));
    }
    Ok(output)
}

/// Published native manifest and artifact identities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeManifestOutcome {
    pub manifest: PathBuf,
    pub lift: LiftInputs,
    pub link: String,
    pub abi_signature: String,
    pub abi_version: u64,
    pub build_id: String,
    pub artifact_size: u64,
}

/// Read the `lift` object from the shared legacy `build/install-manifest.json`. A missing or
/// invalid value is an error: the native build must prove it compiled the same inputs.
pub fn windows_lift(install_root: &Path) -> Result<Value, String> {
    let path = install_root.join("build").join("install-manifest.json");
    let bytes =
        fs::read(&path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?;
    match value.get("lift") {
        Some(Value::Object(map)) if !map.is_empty() => Ok(Value::Object(map.clone())),
        _ => Err(format!("{} has no non-empty `lift` entry", path.display())),
    }
}

/// Recompute the lift entry from the exact ExeFS input, sites and installed lifter.
pub fn native_lift(install_root: &Path) -> Result<LiftInputs, String> {
    // The native build script (`write_native_manifest.py`) recomputes the lift from
    // `<install>/app/xc2/sites`, so this predicate must read the same root or a correct manifest
    // would look stale.
    native_lift_in(install_root, &install_root.join("app"))
}

/// [`native_lift`] with an explicit payload root. Setup already knows the root the installed
/// engine runs from, so its resume gate uses this instead of assuming `<install>/app`.
pub fn native_lift_in(install_root: &Path, payload_root: &Path) -> Result<LiftInputs, String> {
    let exefs = super::exefs_input::resolve(install_root)?.path;
    let sites = payload_root.join("xc2").join("sites");
    Ok(lift_inputs_hash(payload_root, &exefs, &sites))
}

/// True when the `lift` object in `build/install-manifest.json` still describes the current
/// patched ExeFS, sites file and installed lifter.
///
/// `lift_is_reusable` only proves the seven module files and a non-empty manifest entry exist.
/// A payload migration changes `xc2/sites/sites-main.txt` while the lifted C++ and recorded
/// fingerprints stay on disk, so existence alone would let Setup skip the lift and then fail the
/// native manifest write. This comparison is recomputed on every call and never consults a
/// migration marker. Read-only.
pub fn native_lift_current_in(install_root: &Path, payload_root: &Path) -> bool {
    let Ok(recorded) = windows_lift(install_root) else {
        return false;
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded) else {
        return false;
    };
    match native_lift_in(install_root, payload_root) {
        Ok(current) => current == recorded,
        Err(_) => false,
    }
}

/// [`native_lift_current_in`] with the payload root the native build script reads.
pub fn native_lift_current(install_root: &Path) -> bool {
    native_lift_current_in(install_root, &install_root.join("app"))
}

/// The modules whose lift output no longer matches the recorded lift entry. An empty result means
/// every module is reusable; a non-empty result names only the affected modules, so a caller can
/// re-lift those and keep the rest. A changed lifter invalidates every module.
pub fn native_lift_stale_modules_in(install_root: &Path, payload_root: &Path) -> Vec<String> {
    let Ok(recorded) = windows_lift(install_root) else {
        return Vec::new();
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded) else {
        return Vec::new();
    };
    let Ok(current) = native_lift_in(install_root, payload_root) else {
        return Vec::new();
    };
    let tool_changed = recorded.tool != current.tool;
    MODULES
        .iter()
        .filter(|module| {
            let module: &str = module;
            tool_changed || recorded.modules.get(module) != current.modules.get(module)
        })
        .map(|module| (*module).to_string())
        .collect()
}

/// [`native_lift_stale_modules_in`] with the payload root the native build script reads.
pub fn native_lift_stale_modules(install_root: &Path) -> Vec<String> {
    native_lift_stale_modules_in(install_root, &install_root.join("app"))
}

/// Recompute the native ABI signature from the generated-code contract.
///
/// `NXRECOMP_ABI_VERSION` and `nxrt::kAbiVersion` must agree; the signature hashes every
/// `recomp/include/nxrecomp/*.h` and `include/nxrt/abi.h`. This replaces the Windows
/// `runtime_abi_signature()` PE-export hash for an ELF target.
pub fn native_abi(runtime_native: &Path) -> Result<Value, String> {
    let ctx = runtime_native
        .join("recomp")
        .join("include")
        .join("nxrecomp")
        .join("ctx.h");
    let abi_h = runtime_native.join("include").join("nxrt").join("abi.h");
    for needed in [&ctx, &abi_h] {
        if !needed.is_file() {
            return Err(format!(
                "native ABI header {} is missing; point the launcher at the runtime-native tree used for the build",
                needed.display()
            ));
        }
    }
    let version = parse_define_u64(
        &fs::read_to_string(&ctx)
            .map_err(|error| format!("could not read {}: {error}", ctx.display()))?,
        "NXRECOMP_ABI_VERSION",
    )?;
    let k_abi = parse_constexpr_u64(
        &fs::read_to_string(&abi_h)
            .map_err(|error| format!("could not read {}: {error}", abi_h.display()))?,
        "kAbiVersion",
    )?;
    if k_abi != version {
        return Err(format!(
            "NXRECOMP_ABI_VERSION={version} but nxrt::kAbiVersion={k_abi}; the runtime and generated code disagree"
        ));
    }

    let mut headers = BTreeMap::new();
    let mut pairs: Vec<(String, PathBuf)> = Vec::new();
    let nxrecomp = runtime_native
        .join("recomp")
        .join("include")
        .join("nxrecomp");
    let mut names: Vec<PathBuf> = fs::read_dir(&nxrecomp)
        .map_err(|error| format!("could not list {}: {error}", nxrecomp.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("h"))
        })
        .collect();
    names.sort();
    for path in &names {
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| format!("non-UTF-8 header name in {}", nxrecomp.display()))?;
        let label = format!("nxrecomp/{name}");
        headers.insert(label.clone(), Value::String(sha256_of_file(path)));
        pairs.push((label, path.clone()));
    }
    let abi_label = "nxrt/abi.h".to_string();
    headers.insert(abi_label.clone(), Value::String(sha256_of_file(&abi_h)));
    pairs.push((abi_label, abi_h));

    let signature = hash_named_files(&mut pairs);
    Ok(json!({
        "source": "nxrecomp_headers",
        "note": "NXRECOMP_ABI_VERSION + recomp headers; no PE exports (ELF target)",
        "version": version,
        "kAbiVersion": k_abi,
        "headers": headers,
        "count": headers.len(),
        "sha256": signature,
    }))
}

/// `#define NAME value`.
fn parse_define_u64(text: &str, name: &str) -> Result<u64, String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(&format!("#define {name}")) {
            let number: String = rest
                .trim()
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            if !number.is_empty() {
                return number
                    .parse()
                    .map_err(|error| format!("invalid {name}: {error}"));
            }
        }
    }
    Err(format!("{name} was not found"))
}

/// `constexpr uint32_t NAME = value;`.
fn parse_constexpr_u64(text: &str, name: &str) -> Result<u64, String> {
    let marker = name.to_string();
    for line in text.lines() {
        let Some(index) = line.find(&marker) else {
            continue;
        };
        let rest = &line[index + marker.len()..];
        let Some(eq) = rest.find('=') else {
            continue;
        };
        let number: String = rest[eq + 1..]
            .trim()
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if !number.is_empty() {
            return number
                .parse()
                .map_err(|error| format!("invalid {name}: {error}"));
        }
    }
    Err(format!("{name} was not found"))
}

/// The stub hash upstream `link_inputs_hash` uses: `xc2_stub.cpp` plus `xc2_modules.h`.
pub fn native_stub_hash(upstream: &Path) -> String {
    let mut pairs = vec![
        (
            "xc2/src/xc2_stub.cpp".to_string(),
            upstream.join("src").join("xc2_stub.cpp"),
        ),
        (
            "xc2/src/xc2_modules.h".to_string(),
            upstream.join("src").join("xc2_modules.h"),
        ),
    ];
    hash_named_files(&mut pairs)
}

/// The `nav_patch` entry of the XC2 `link` payload and manifest document.
///
/// The Python writer records `{"name": <file name>, "sha256": <sha256_of_file>}` when `--nav-patch`
/// is passed, and `{}` when it is not. The launcher runs the same script with the maintained patch,
/// so it must record the same shape or its `link` (and the manifest it writes after the script) would
/// silently stop covering the patch. A missing file is `{}`, the same "no patch" entry, so a
/// fixture without the patch and a checkout that omits it still agree with the Python writer.
pub fn nav_patch_payload(runtime_native: &Path) -> Value {
    let path = runtime_native.join(NATIVE_NAV_PATCH_REL);
    match fs::read(&path) {
        Ok(bytes) => {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            json!({ "name": name, "sha256": format!("{:x}", hasher.finalize()) })
        }
        Err(_) => json!({}),
    }
}
/// Serialize `value` like Python's `json.dumps(sort_keys=True)` with default separators.
///
/// The pinned Python manifest writer uses the same serialization for the link hash. Matching it
/// keeps the Rust writer and the standalone `write_native_manifest.py` in agreement for the same
/// inputs instead of silently producing a different `link` string.
pub fn python_json_sorted(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(map) => {
                out.push('{');
                let mut first = true;
                for (key, value) in map {
                    if !first {
                        out.push_str(", ");
                    }
                    first = false;
                    out.push_str(&serde_json::to_string(key).expect("string serializes"));
                    out.push_str(": ");
                    write(value, out);
                }
                out.push('}');
            }
            Value::Array(values) => {
                out.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write(value, out);
                }
                out.push(']');
            }
            other => out.push_str(&serde_json::to_string(other).expect("JSON value serializes")),
        }
    }
    let mut sorted = value.clone();
    sort_keys(&mut sorted);
    let mut out = String::new();
    write(&sorted, &mut out);
    out
}

fn sort_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (key, mut child) in std::mem::take(map) {
                sort_keys(&mut child);
                sorted.insert(key, child);
            }
            map.extend(sorted);
        }
        Value::Array(values) => values.iter_mut().for_each(sort_keys),
        _ => {}
    }
}

/// Canonical compiler identity recorded in every native manifest and link fingerprint.
///
/// The document matches `native_manifest_lib.compiler_identity`: compiler basename, executable
/// SHA-256, normalized `--version`, target triple and ISA/ABI macro digest, plus the digest over
/// that object. It never embeds raw version text or paths in the manifest.
fn compiler_output(args: &[&str], cxx: &str) -> Option<(i32, String)> {
    let mut command = std::process::Command::new(cxx);
    command.args(args).env("LC_ALL", "C");
    let output = crate::platform::process::quiet_command(&mut command)
        .output()
        .ok()?;
    let code = output.status.code().unwrap_or(127);
    Some((code, String::from_utf8_lossy(&output.stdout).into_owned()))
}

fn normalized_compiler_lines(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(str::to_string)
        .collect()
}

fn normalized_compiler_text(text: &str) -> String {
    normalized_compiler_lines(text)
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

pub fn native_compiler_identity(cxx: &str) -> Value {
    let command = Path::new(cxx)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(cxx)
        .to_string();
    let resolved = if cxx.contains('/') || cxx.contains('\\') {
        Some(PathBuf::from(cxx))
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(cxx))
            .find(|candidate| candidate.is_file())
            .or_else(|| Some(PathBuf::from(cxx)))
    };
    let mut executable_sha = "missing".to_string();
    if let Some(path) = resolved.as_ref() {
        if path.is_file() {
            let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            executable_sha = match fs::read(real) {
                Ok(bytes) => {
                    let mut hasher = Sha256::new();
                    hasher.update(&bytes);
                    format!("{:x}", hasher.finalize())
                }
                Err(_) => "unreadable".to_string(),
            };
        }
    }
    let version_norm = match compiler_output(&["--version"], cxx) {
        Some((0, out)) => normalized_compiler_text(&out),
        _ => "unavailable".to_string(),
    };
    let target = match compiler_output(&["-dumpmachine"], cxx) {
        Some((0, out)) => normalized_compiler_lines(&out)
            .into_iter()
            .next()
            .filter(|line| !line.is_empty())
            .unwrap_or_else(|| "unavailable".to_string()),
        _ => "unavailable".to_string(),
    };
    let null_device = if cfg!(windows) { "nul" } else { "/dev/null" };
    let macro_lines: Vec<String> =
        match compiler_output(&["-dM", "-E", "-x", "c++", null_device], cxx) {
            Some((0, out)) => {
                let mut lines: Vec<String> = normalized_compiler_lines(&out)
                    .into_iter()
                    .filter(|line| !line.is_empty())
                    .collect();
                lines.sort();
                lines
            }
            _ => vec!["unavailable".to_string()],
        };
    let macro_value = json!({
        "schema": "nxrt.compiler-macros/1",
        "platform_namespace": platform_namespace_value(),
        "lines": macro_lines,
    });
    let macro_digest = hex_bytes(
        serde_json::to_string(&macro_value)
            .expect("compiler macro payload serializes")
            .as_bytes(),
    );
    let mut document = serde_json::Map::new();
    document.insert("command".into(), Value::String(command));
    document.insert("executable_sha256".into(), Value::String(executable_sha));
    document.insert(
        "version_sha256".into(),
        Value::String(hex_bytes(version_norm.as_bytes())),
    );
    document.insert(
        "target_sha256".into(),
        Value::String(hex_bytes(target.as_bytes())),
    );
    document.insert("isa_abi_macros_sha256".into(), Value::String(macro_digest));
    let mut identity_payload = document.clone();
    identity_payload.insert(
        "schema".into(),
        Value::String("nxrt.native-compiler-identity/1".into()),
    );
    identity_payload.insert(
        "platform_namespace".into(),
        Value::String(platform_namespace_value().into()),
    );
    document.insert(
        "identity".into(),
        Value::String(hex_bytes(
            serde_json::to_string(&Value::Object(identity_payload))
                .expect("compiler identity payload serializes")
                .as_bytes(),
        )),
    );
    Value::Object(document)
}

fn platform_namespace_value() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux-elf"
    } else if cfg!(target_os = "windows") {
        "windows-pe-coff"
    } else if cfg!(target_os = "macos") {
        "darwin-macho"
    } else {
        "generic-unknown"
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub fn native_compiler_identity_from_env() -> Value {
    let cxx = std::env::var("CXX").unwrap_or_else(|_| "clang++".to_string());
    native_compiler_identity(&cxx)
}

/// Compute the native `link` hash from the same payload the pinned Python writer uses.
///
/// The XC2 payload is `{abi, cpu, stub, lift, nav_patch, compiler}`; `nav_patch` is what makes a
/// change to the maintained nav-overlay patch change the fingerprint (the patch is compiled into
/// the ELF), and the compiler identity forces a relink after a toolchain change.
pub fn native_link_hash(
    abi: &Value,
    stub: &str,
    lift: &LiftInputs,
    nav_patch: &Value,
    compiler: &Value,
) -> String {
    let payload = json!({
        "abi": abi,
        "cpu": NATIVE_CPU_VARIANT,
        "stub": stub,
        "lift": serde_json::to_value(lift).expect("lift serializes"),
        "nav_patch": nav_patch,
        "compiler": compiler,
    });
    let text = python_json_sorted(&payload);
    hex_bytes(text.as_bytes())
}

/// The link hash for native targets with a runtime closure (XB3, XB1 DE and XBX): the shared
/// `{abi, cpu, stub, closure, lift, compiler}` payload serialized like the Python writer.
pub fn native_link_hash_with_closure(
    abi: &Value,
    stub: &str,
    closure: &str,
    lift: &LiftInputs,
    compiler: &Value,
) -> String {
    let payload = json!({
        "abi": abi,
        "cpu": NATIVE_CPU_VARIANT,
        "stub": stub,
        "closure": closure,
        "lift": serde_json::to_value(lift).expect("lift serializes"),
        "compiler": compiler,
    });
    let text = python_json_sorted(&payload);
    hex_bytes(text.as_bytes())
}

/// The directory the shared runtime archives are linked from: `$NXRT_GFX_BUILD` when set,
/// otherwise the shared per-user managed cache
/// (`$XDG_CACHE_HOME/xenoblade-launcher/runtime-build` or
/// `$HOME/.cache/xenoblade-launcher/runtime-build`). The `runtime_native` argument is unused
/// because the directory is shared across checkouts and is not derived from a source tree.
pub fn native_runtime_build_dir(_runtime_native: &Path) -> Option<PathBuf> {
    super::native_runtime::runtime_build_dir()
}

/// Append every regular file under `root` as `<label_prefix>/<relative path>`.
///
/// The order does not matter for [`hash_named_files`] (it sorts by label), but directory entries
/// are visited in sorted order anyway so the walk itself is deterministic on every host.
fn collect_tree(
    root: &Path,
    label_prefix: &str,
    skip_dirs: &[&str],
    out: &mut Vec<(String, PathBuf)>,
) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                let name = path.file_name().and_then(|name| name.to_str());
                if skip_dirs.contains(&name.unwrap_or_default()) {
                    continue;
                }
                stack.push(path);
            } else if path.is_file() {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                out.push((
                    format!(
                        "{label_prefix}/{}",
                        relative.to_string_lossy().replace('\\', "/")
                    ),
                    path,
                ));
            }
        }
    }
}

/// Everything that decides the XC2 `xc2_boot` ELF apart from the lift: the shared runtime
/// sources, the XC2 game adapter, the boot translation units and their maintained patch, the
/// build script (flags/includes/defines/archive list) and the prebuilt runtime archives
/// themselves.
///
/// This is the XB2 counterpart of `xb3::xb3_native_closure_hash`. The `link` identity covers
/// `{abi, cpu, stub, lift, nav_patch}` but not the shared runtime archives, so a shared-runtime
/// change would otherwise leave the recorded identity unchanged and let an incremental update
/// reuse an executable linked against the old archives. Hashing the closure forces a relink.
///
/// Missing files contribute nothing (the same rule as [`hash_named_files`]): a deleted archive or
/// absent runtime tree must not make the identity uncomputable, it makes the build script fail
/// with `missing: ...` instead.
pub fn native_closure_hash(runtime_native: &Path, upstream: &Path) -> String {
    native_closure_hash_in(
        runtime_native,
        upstream,
        native_runtime_build_dir(runtime_native).as_deref(),
    )
}

/// [`native_closure_hash`] with an explicit archive directory, so a test pins the algorithm
/// without mutating `NXRT_GFX_BUILD` for the rest of the suite.
pub fn native_closure_hash_in(
    runtime_native: &Path,
    upstream: &Path,
    runtime_build: Option<&Path>,
) -> String {
    let mut pairs: Vec<(String, PathBuf)> = Vec::new();
    collect_tree(&runtime_native.join("src"), "src", &["tests"], &mut pairs);
    collect_tree(
        &runtime_native.join("include"),
        "include",
        &["tests"],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("recomp").join("include"),
        "recomp",
        &[],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("games").join("xc2ns2"),
        "games/xc2ns2",
        &["tests"],
        &mut pairs,
    );

    let native_target = runtime_native.join("targets").join("xc2ns2").join("native");
    for name in NATIVE_BOOT_TARGET_FILES {
        pairs.push((format!("target/{name}"), native_target.join(name)));
    }
    collect_tree(
        &native_target.join("patches"),
        "target/patches",
        &[],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("targets").join("shared"),
        "target/shared",
        &[],
        &mut pairs,
    );

    for name in NATIVE_BOOT_UPSTREAM_SOURCES {
        pairs.push((
            format!("upstream/src/{name}"),
            upstream.join("src").join(name),
        ));
    }

    if let Some(build) = runtime_build {
        for name in NATIVE_RUNTIME_ARCHIVES {
            pairs.push((format!("runtime/{name}"), build.join(name)));
        }
        if let Some(archive) = crate::upscaler::ngx_link_archive(runtime_build) {
            pairs.push(("runtime/ngx/libnvsdk_ngx.a".to_string(), archive));
        }
    }

    hash_named_files(&mut pairs)
}

/// True when the compiler identity recorded in the native manifest matches the current one.
pub fn native_compiler_current(install_root: &Path, current: &str) -> bool {
    read_native_manifest_field(install_root, "compiler")
        .and_then(|value| {
            value
                .get("identity")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|recorded| recorded == current)
}

/// The link identity the XC2 `link` gate is computed from: the stub hash (the upstream module
/// table sources), the runtime closure above and the compiler identity that produced the ELF.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb2LinkIdentity {
    pub stub: String,
    pub closure: String,
    pub compiler: String,
}

impl Xb2LinkIdentity {
    /// Recompute all halves from the current source trees and the effective runtime build
    /// directory ([`native_runtime_build_dir`]).
    pub fn compute(runtime_native: &Path, upstream: &Path) -> Self {
        Self::compute_in(
            runtime_native,
            upstream,
            native_runtime_build_dir(runtime_native).as_deref(),
        )
    }

    /// [`Xb2LinkIdentity::compute`] with an explicit archive directory. Tests use this so a
    /// fixture does not depend on the host's managed cache.
    pub fn compute_in(
        runtime_native: &Path,
        upstream: &Path,
        runtime_build: Option<&Path>,
    ) -> Self {
        let compiler = native_compiler_identity_from_env();
        Self {
            stub: native_stub_hash(upstream),
            closure: native_closure_hash_in(runtime_native, upstream, runtime_build),
            compiler: compiler
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }
}

/// Whether the caller could prove a link is current, and what a missing proof means.
///
/// A packaged deploy ships no launcher sources: the executable and its manifest are the only
/// evidence available, so they remain authoritative. A source-backed install whose build script
/// or source trees are present but unreadable cannot recompute the current identity, so an
/// executable that cannot be proven current must be relinked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkIdentityState<T> {
    /// Recomputed from the current sources: reuse only while the recorded manifest agrees.
    Current(T),
    /// No launcher sources or build script exist at all (packaged deploy). The executable plus the
    /// manifest it wrote are the only available evidence, so reuse them.
    Unavailable(String),
    /// The launcher sources exist but an input needed to recompute the identity is missing or
    /// unreadable. A stale executable must never be accepted.
    Invalid(String),
}

impl<T> LinkIdentityState<T> {
    /// The reason when no identity could be computed, for logs and diagnostics.
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Current(_) => None,
            Self::Unavailable(detail) | Self::Invalid(detail) => Some(detail),
        }
    }

    pub fn is_current(&self) -> bool {
        matches!(self, Self::Current(_))
    }
}

/// True when the stub hash recorded in the native manifest matches `current_stub`.
///
/// The lift only describes the patched ExeFS, sites and lifter. A change to the upstream module
/// table (`xc2_stub.cpp`/`xc2_modules.h`) leaves the lift identical while the linked `xc2_boot`
/// still carries the old table, so the recorded stub is the evidence that the executable was
/// linked from the current sources. Read-only.
pub fn native_stub_current(install_root: &Path, current_stub: &str) -> bool {
    read_native_manifest_field(install_root, "stub")
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|recorded| recorded == current_stub)
}

/// True when the runtime closure recorded in the native manifest matches `current_closure`,
/// which the caller recomputes with [`native_closure_hash`].
///
/// An older manifest without `closure` fails the check and forces one relink instead of being
/// trusted. Read-only.
pub fn native_closure_current(install_root: &Path, current_closure: &str) -> bool {
    read_native_manifest_field(install_root, "closure")
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|recorded| recorded == current_closure)
}

fn read_native_manifest_field(install_root: &Path, key: &str) -> Option<Value> {
    let manifest = install_root.join(NATIVE_MANIFEST_REL);
    let bytes = fs::read(manifest).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get(key).cloned()
}

/// True when the `lift` object in the native manifest still describes the current patched ExeFS,
/// sites and installed lifter.
///
/// The shared legacy `build/install-manifest.json` `lift` entry and the native manifest are
/// written by different programs. A lift that ran after that entry was updated has a fresh
/// `build/install-manifest.json` but the previous `build/native/install-manifest.json`; accepting
/// that manifest would reuse an ELF that was linked from the older lifted code. Read-only.
pub fn native_manifest_lift_current(install_root: &Path) -> bool {
    let Some(recorded) = read_native_manifest_field(install_root, "lift") else {
        return false;
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded) else {
        return false;
    };
    match native_lift(install_root) {
        Ok(current) => current == recorded,
        Err(_) => false,
    }
}

/// True when the manifest's `artifact` block names the executable that is on disk.
///
/// A native link writes `xc2_boot` before the manifest writer verifies the lift. When that
/// verification fails, the new executable stays on disk beside the previous manifest. Comparing
/// the recorded SHA-256 and size with the file makes the failed write an unverified link, not a
/// valid one. Read-only.
pub(crate) fn manifest_artifact_matches(
    install_root: &Path,
    executable: &str,
    manifest_rel: &str,
) -> bool {
    let exe = install_root.join(executable);
    let Ok(metadata) = fs::metadata(&exe) else {
        return false;
    };
    let Ok(bytes) = fs::read(install_root.join(manifest_rel)) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(artifact) = value.get("artifact") else {
        return false;
    };
    let recorded_size = artifact.get("size").and_then(Value::as_u64);
    let recorded_sha = artifact.get("sha256").and_then(Value::as_str);
    recorded_size == Some(metadata.len())
        && recorded_sha.is_some_and(|sha| {
            sha.eq_ignore_ascii_case(&super::native_artifacts::sha256_of_file(&exe))
        })
}

/// The complete XC2 native link-reuse predicate.
///
/// A **current** identity reuses the executable only while the recorded stub and runtime closure
/// still match the sources. A **packaged deploy** with no launcher sources keeps the ELF/manifest
/// evidence as the authority. An **invalid** identity (the sources exist but cannot be read) never
/// reuses: the caller has to relink so the executable is rebuilt from provable inputs.
///
/// Every state additionally requires the executable to be the one the native manifest describes
/// and the manifest's lift to match the current patched ExeFS/sites/lifter. Without those two, a
/// relift (or a failed manifest write) would leave Setup free to reuse an ELF built from other
/// code.
pub fn native_link_reusable_with(
    install_root: &Path,
    current: &LinkIdentityState<Xb2LinkIdentity>,
) -> bool {
    if !native_ready(install_root) {
        return false;
    }
    if !native_lift_current(install_root) || !native_manifest_lift_current(install_root) {
        return false;
    }
    match current {
        LinkIdentityState::Current(identity) => {
            native_stub_current(install_root, &identity.stub)
                && native_closure_current(install_root, &identity.closure)
                && native_compiler_current(install_root, &identity.compiler)
        }
        LinkIdentityState::Unavailable(_) => {
            let compiler = native_compiler_identity_from_env();
            let current = compiler
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default();
            native_compiler_current(install_root, current)
        }
        LinkIdentityState::Invalid(_) => false,
    }
}

/// Read the ELF identity (`size`, SHA-256, Build ID). It never accepts a PE.
pub fn elf_identity(exe: &Path) -> Result<Value, String> {
    elf_identity_named(exe, NATIVE_EXECUTABLE)
}

/// As [`elf_identity`], with an explicit artifact name. The native target writes `xc3_boot`, so the
/// XB3 manifest must not record a `xc2_boot` path; everything else (ELF class, type, machine, size,
/// SHA-256, GNU Build ID) is read from the file and never guessed.
pub fn elf_identity_named(exe: &Path, path_label: &str) -> Result<Value, String> {
    let bytes =
        fs::read(exe).map_err(|error| format!("could not read {}: {error}", exe.display()))?;
    if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" {
        return Err(format!("{} is not an ELF file", exe.display()));
    }
    if bytes[4] != 2 || bytes[5] != 1 {
        return Err(format!(
            "{} is not a 64-bit little-endian ELF",
            exe.display()
        ));
    }
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    let e_shoff = u64::from_le_bytes(bytes[40..48].try_into().expect("8 bytes"));
    let e_shentsize = u16::from_le_bytes([bytes[58], bytes[59]]) as u64;
    let e_shnum = u16::from_le_bytes([bytes[60], bytes[61]]) as u64;

    let mut build_id: Option<String> = None;
    for index in 0..e_shnum {
        let base = e_shoff
            .checked_add(index * e_shentsize)
            .ok_or_else(|| "ELF section table overflow".to_string())? as usize;
        if base + 40 > bytes.len() {
            break;
        }
        let sh_type = u32::from_le_bytes(bytes[base + 4..base + 8].try_into().expect("4 bytes"));
        if sh_type != 7 {
            continue;
        }
        let sh_offset =
            u64::from_le_bytes(bytes[base + 24..base + 32].try_into().expect("8 bytes")) as usize;
        let sh_size =
            u64::from_le_bytes(bytes[base + 32..base + 40].try_into().expect("8 bytes")) as usize;
        let mut pos = sh_offset;
        let end = sh_offset.saturating_add(sh_size).min(bytes.len());
        while pos + 12 <= end {
            let namesz =
                u32::from_le_bytes(bytes[pos..pos + 4].try_into().expect("4 bytes")) as usize;
            let descsz =
                u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().expect("4 bytes")) as usize;
            let ntype = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().expect("4 bytes"));
            let name_end = pos + 12 + ((namesz + 3) & !3);
            let desc_start = name_end;
            let desc_end = desc_start.saturating_add(descsz);
            let name = bytes
                .get(pos + 12..(pos + 12 + namesz).min(bytes.len()))
                .unwrap_or_default();
            let name = name.strip_suffix(&[0]).unwrap_or(name);
            if ntype == 3 && name == b"GNU" && desc_end <= end {
                build_id = Some(
                    bytes[desc_start..desc_end]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect(),
                );
                break;
            }
            pos = (desc_end + 3) & !3;
        }
        if build_id.is_some() {
            break;
        }
    }
    let build_id = build_id.ok_or_else(|| format!("{} has no GNU build-id note", exe.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(json!({
        "path": path_label,
        "format": "ELF 64-bit LSB executable, x86-64",
        "elf_type": if e_type == 2 { "EXEC" } else if e_type == 3 { "DYN" } else { "OTHER" },
        "machine": e_machine,
        "size": bytes.len() as u64,
        "sha256": format!("{:x}", hasher.finalize()),
        "build_id": build_id,
    }))
}

/// Write `<install>/build/native/install-manifest.json` after verifying the lift matches the
/// shared legacy `build/install-manifest.json` entry and the artifact is an ELF.
///
/// Write to a unique temporary file and replace the destination atomically, retrying on Windows
/// if a reader holds the file open. The
/// `version: 1` schema is preserved. Nothing outside `build/native/` is modified.
pub fn write_native_manifest(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
) -> Result<NativeManifestOutcome, String> {
    write_native_manifest_in(
        install_root,
        runtime_native,
        upstream,
        native_runtime_build_dir(runtime_native).as_deref(),
    )
}

/// [`write_native_manifest`] with an explicit archive directory. The production path uses the
/// managed cache; tests pass their fixture tree.
pub fn write_native_manifest_in(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
    runtime_build: Option<&Path>,
) -> Result<NativeManifestOutcome, String> {
    let previous = windows_lift(install_root)?;
    let lift = native_lift(install_root)?;
    let computed = serde_json::to_value(&lift).expect("lift serializes");
    if computed != previous {
        return Err(format!(
            "Native link verification failed: the recorded lift does not match the current patched ExeFS, sites or lifter. Native link cannot be verified or reused; run the lift step again. Recorded (build/install-manifest.json): {previous}; current: {computed}"
        ));
    }

    let abi = native_abi(runtime_native)?;
    let abi_signature = abi
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let abi_version = abi
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let stub = native_stub_hash(upstream);
    let nav_patch = nav_patch_payload(runtime_native);
    let compiler = native_compiler_identity_from_env();
    let compiler_identity = compiler
        .get("identity")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let link = native_link_hash(&abi, &stub, &lift, &nav_patch, &compiler);
    let identity = Xb2LinkIdentity::compute_in(runtime_native, upstream, runtime_build);

    let exe = install_root.join(NATIVE_EXECUTABLE);
    let artifact = elf_identity(&exe)?;
    let build_id = artifact
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let artifact_size = artifact
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();

    // The build script writes the manifest immediately after its link. If the shared archives
    // were replaced between that write and this one (a concurrent cmake/ninja rebuild, a second
    // Setup), the recomputed closure no longer describes the linked libraries. Refuse to write a
    // manifest for an executable whose linked archives do not match the current closure; the
    // caller relinks instead. A manifest without `closure` is replaced.
    let manifest = install_root.join(NATIVE_MANIFEST_REL);
    if let Ok(bytes) = fs::read(&manifest) {
        if let Ok(existing) = serde_json::from_slice::<Value>(&bytes) {
            let same_executable = existing
                .get("artifact")
                .and_then(|value| value.get("sha256"))
                .and_then(Value::as_str)
                .zip(artifact.get("sha256").and_then(Value::as_str))
                .is_some_and(|(recorded, current)| recorded == current);
            if same_executable {
                if let Some(recorded) = existing.get("closure").and_then(Value::as_str) {
                    if recorded != identity.closure {
                        return Err(format!(
                            "runtime closure changed after the build script's link (recorded {recorded}, current runtime is {}); a shared runtime archive was rebuilt or replaced during the link. Rerun Setup so the executable is linked against the current archives.",
                            identity.closure
                        ));
                    }
                }
                if let Some(recorded) = existing
                    .get("compiler")
                    .and_then(|value| value.get("identity"))
                    .and_then(Value::as_str)
                {
                    if recorded != compiler_identity {
                        return Err(format!(
                            "compiler identity changed after the build script's link (recorded {recorded}, current is {compiler_identity}); rerun Setup so the executable is linked with the current compiler."
                        ));
                    }
                }
            }
        }
    }

    let mut document = json!({
        "version": 1_u64,
        "lift": computed,
        "link": link,
        "abi": abi,
        "cpu": NATIVE_CPU_VARIANT,
        "stub": stub,
        "closure": identity.closure,
        "nav_patch": nav_patch,
        "artifact": artifact,
        "lift_reused_from": "build/install-manifest.json",
    });
    document
        .as_object_mut()
        .expect("manifest is an object")
        .insert("compiler".into(), compiler);
    // Unique temporary sibling plus the host's atomic replacement; on Windows the replace
    // retries while a reader holds the manifest open.
    let store = crate::platform::persistence::JsonStore::new(
        std::sync::Arc::new(crate::platform::fs::SystemHostFs),
        &manifest,
    );
    store.write(&document).map_err(|error| error.to_string())?;

    Ok(NativeManifestOutcome {
        manifest,
        lift,
        link,
        abi_signature,
        abi_version,
        build_id,
        artifact_size,
    })
}

/// Readiness predicate shared by Setup and the GUI: the ELF, a non-empty native manifest `link`,
/// and the manifest's `artifact` block naming that exact executable.
///
/// The last term matters because the native build writes the ELF before the manifest writer
/// verifies the lift. If that verification fails, the old manifest is still present; without the
/// artifact comparison Play would accept the unverified replacement.
pub fn native_ready(install_root: &Path) -> bool {
    let exe = install_root.join(NATIVE_EXECUTABLE);
    exe.is_file()
        && super::native_link::is_elf(&exe)
        && crate::setup::manifest::link_present(&install_root.join(NATIVE_MANIFEST_REL))
        && manifest_artifact_matches(install_root, NATIVE_EXECUTABLE, NATIVE_MANIFEST_REL)
}

/// A small helper used by diagnostics: the lift fingerprint of one module file. Kept public so a
/// test can pin the upstream `size:sha` format without reaching into a private helper.
pub fn module_fingerprint(path: &Path) -> String {
    file_fingerprint(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn python_sha256_json(value: &Value) -> String {
        let text = python_json_sorted(value);
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    /// The fixture tree's archive directory, passed explicitly so the test does not read the
    /// host's managed cache.
    fn write_manifest(
        install_root: &Path,
        runtime_native: &Path,
        upstream: &Path,
    ) -> Result<NativeManifestOutcome, String> {
        write_native_manifest_in(
            install_root,
            runtime_native,
            upstream,
            Some(&install_root.join("runtime-native/build")),
        )
    }

    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-native-build-{}-{tag}-{}",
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

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    /// A minimal lift, patched ExeFS, shared legacy manifest and runtime headers.
    fn fixture(root: &Path) -> (PathBuf, PathBuf, LiftInputs) {
        let payload = root.join("app");
        let nx = payload
            .join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("nxrecomp");
        fs::create_dir_all(&nx).unwrap();
        fs::write(nx.join("__init__.py"), b"# nxrecomp\n").unwrap();
        let sites = payload.join("xc2").join("sites");
        fs::create_dir_all(&sites).unwrap();

        let exefs = root.join("build").join("exefs-patched");
        for module in MODULES {
            write(&exefs.join(module), format!("module-{module}").as_bytes());
            write(
                &sites.join(format!("sites-{module}.txt")),
                format!("site-{module}").as_bytes(),
            );
        }
        write(&exefs.join("m3_state.json"), br#"{"active":true}"#);
        for module in MODULES {
            write(
                &root
                    .join("build")
                    .join("lift")
                    .join(module)
                    .join(format!("module_{module}.cpp")),
                b"// lifted\n",
            );
        }
        let lift = lift_inputs_hash(&payload, &exefs, &sites);
        write(
            &root.join("build/install-manifest.json"),
            serde_json::to_string(&json!({"version": 1, "lift": lift}))
                .unwrap()
                .as_bytes(),
        );

        let runtime_native = root.join("runtime-native");
        write(
            &runtime_native.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        );
        write(
            &runtime_native.join("recomp/include/nxrecomp/ctx_types.h"),
            b"// types\n",
        );
        write(
            &runtime_native.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        );
        let upstream = root.join("upstream/xc2");
        write(&upstream.join("src/xc2_stub.cpp"), b"// stub\n");
        write(&upstream.join("src/xc2_modules.h"), b"// modules\n");

        // A minimal ELF with a GNU build-id note. Not executable code; only identity is read.
        write(&root.join("xc2_boot"), &elf_with_build_id(b"abc123"));
        (runtime_native, upstream, lift)
    }

    /// ELF64 header + one SHT_NOTE section containing a GNU build-id.
    fn elf_with_build_id(build_id: &[u8]) -> Vec<u8> {
        let note_namesz: u32 = 4;
        let note_descsz = build_id.len() as u32;
        let note_len = 12 + note_namesz as usize + note_descsz as usize;
        let note_offset = 64_usize;
        let sh_offset = note_offset + note_len;
        let mut data = vec![0_u8; sh_offset + 64];
        data[..4].copy_from_slice(b"\x7fELF");
        data[4] = 2; // ELFCLASS64
        data[5] = 1; // little endian
        data[6] = 1; // version
        data[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
        data[18..20].copy_from_slice(&62_u16.to_le_bytes()); // x86-64
        data[20..24].copy_from_slice(&1_u32.to_le_bytes());
        data[40..48].copy_from_slice(&(sh_offset as u64).to_le_bytes());
        data[52..54].copy_from_slice(&64_u16.to_le_bytes()); // e_ehsize
        data[58..60].copy_from_slice(&64_u16.to_le_bytes()); // e_shentsize
        data[60..62].copy_from_slice(&1_u16.to_le_bytes()); // e_shnum

        let pos = note_offset;
        data[pos..pos + 4].copy_from_slice(&note_namesz.to_le_bytes());
        data[pos + 4..pos + 8].copy_from_slice(&note_descsz.to_le_bytes());
        data[pos + 8..pos + 12].copy_from_slice(&3_u32.to_le_bytes()); // NT_GNU_BUILD_ID
        data[pos + 12..pos + 16].copy_from_slice(b"GNU\0");
        let desc = pos + 12 + note_namesz as usize;
        data[desc..desc + build_id.len()].copy_from_slice(build_id);

        let sh = sh_offset;
        data[sh + 4..sh + 8].copy_from_slice(&7_u32.to_le_bytes()); // SHT_NOTE
        data[sh + 24..sh + 32].copy_from_slice(&(note_offset as u64).to_le_bytes());
        data[sh + 32..sh + 40].copy_from_slice(&(note_len as u64).to_le_bytes());
        data[sh + 40..sh + 48].copy_from_slice(&1_u64.to_le_bytes());
        data
    }

    #[test]
    fn a_packaged_launcher_finds_the_runtime_sources_beside_its_binary() {
        let root = TempDir::new("packaged-share");
        let bin = root.path().join("usr/bin");
        let share = root.path().join("usr/share/xenoblade-launcher");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(share.join("runtime-native/targets/xc2ns2/native")).unwrap();
        fs::write(share.join(NATIVE_BUILD_SCRIPT_REL), b"#!/bin/sh\n").unwrap();
        let roots = packaged_runtime_roots(&bin);
        assert_eq!(roots.len(), 1);
        assert_eq!(
            fs::canonicalize(&roots[0]).unwrap(),
            fs::canonicalize(&share).unwrap()
        );
        assert!(roots[0].join(NATIVE_BUILD_SCRIPT_REL).is_file());
        // A legacy launcher directory is accepted too.
        fs::create_dir_all(
            root.path()
                .join("usr/share/xc2-launcher/runtime-native/targets/xc2ns2/native"),
        )
        .unwrap();
        assert_eq!(packaged_runtime_roots(&bin).len(), 2);
    }

    #[test]
    fn writes_a_string_link_and_refuses_a_lift_mismatch() {
        let root = TempDir::new("manifest");
        let (runtime_native, upstream, lift) = fixture(root.path());
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, lift);
        assert_eq!(outcome.link.len(), 64);
        assert_eq!(outcome.abi_version, 3);
        assert_eq!(outcome.build_id, "616263313233"); // hex of "abc123"
        assert_eq!(
            outcome.artifact_size,
            fs::metadata(root.path().join("xc2_boot")).unwrap().len()
        );

        let manifest: Value =
            serde_json::from_slice(&fs::read(root.path().join(NATIVE_MANIFEST_REL)).unwrap())
                .unwrap();
        assert_eq!(manifest["version"], 1);
        assert!(manifest["link"].is_string());
        assert!(manifest["lift"].is_object());
        assert_eq!(manifest["abi"]["version"], 3);
        assert_eq!(manifest["artifact"]["build_id"], "616263313233");
        assert!(manifest.get("runtime_dlls").is_none());

        // A changed patched ExeFS no longer matches the recorded lift.
        write(
            &root.path().join("build/exefs-patched/main"),
            b"changed-main",
        );
        let error = write_manifest(root.path(), &runtime_native, &upstream).unwrap_err();
        assert!(error.contains("Native link verification failed"), "{error}");
        assert!(
            error.contains("Recorded (build/install-manifest.json):"),
            "{error}"
        );
        assert!(error.contains("current:"), "{error}");
    }

    #[test]
    fn a_payload_migration_invalidates_only_the_changed_module() {
        let root = TempDir::new("migration-lift");
        let payload = root.path().join("app");
        let exefs = root.path().join("build/exefs-patched");
        let sites = payload.join("xc2/sites");
        let (_, _, recorded) = fixture(root.path());
        assert!(native_lift_current_in(root.path(), &payload));

        // A v0.4.0 payload changes `main`'s hook table. Every other sites file stays identical,
        // and the installed lifter is the same package.
        write(&sites.join("sites-main.txt"), b"v0.4.0-main-hooks");
        assert!(
            !native_lift_current_in(root.path(), &payload),
            "changed sites must make the recorded lift stale"
        );
        assert_eq!(
            native_lift_stale_modules_in(root.path(), &payload),
            vec!["main".to_string()],
            "only the changed module is lifted again"
        );

        let current = lift_inputs_hash(&payload, &exefs, &sites);
        assert_eq!(
            recorded.tool, current.tool,
            "the installed lifter is unchanged"
        );
        for module in MODULES.iter().filter(|module| **module != "main") {
            assert_eq!(
                recorded.modules[*module], current.modules[*module],
                "{module} must be reused, not lifted again"
            );
        }
        assert_ne!(recorded.modules["main"], current.modules["main"]);
    }

    /// An install that was already migrated to the v0.4.0 `app/` payload carries stale `main`
    /// evidence. Recovery must be driven by the recomputed fingerprints, not by a one-time
    /// migration marker: a later Setup lifts only `main`, records the new lift, and the next run
    /// reuses every module.
    #[test]
    fn an_already_migrated_install_recovers_stale_main_without_a_marker() {
        let root = TempDir::new("migration-recovery");
        let payload = root.path().join("app");
        let exefs = root.path().join("build/exefs-patched");
        let sites = payload.join("xc2/sites");
        let (runtime_native, upstream, _) = fixture(root.path());
        write(&sites.join("sites-main.txt"), b"v0.4.0-main-hooks");

        // The payload is already under `app/`; no migration is pending or recorded anywhere.
        assert!(payload.is_dir());
        assert!(!root.path().join(".migrating").exists());

        // Setup sees a stale lift and runs only that step. The upstream lift rewrites the shared
        // legacy manifest's `lift` entry after it re-lifts the stale module.
        let refreshed = lift_inputs_hash(&payload, &exefs, &sites);
        write(
            &root.path().join("build/install-manifest.json"),
            serde_json::to_vec(&json!({"version": 1, "lift": refreshed}))
                .unwrap()
                .as_slice(),
        );
        assert!(native_lift_current_in(root.path(), &payload));
        assert!(native_lift_stale_modules_in(root.path(), &payload).is_empty());
        assert!(!root.path().join(".migrating").exists());

        // The relink records the refreshed lift, so a subsequent Setup reuses the executable.
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(native_lift_current_in(root.path(), &payload));
        assert!(native_manifest_lift_current(root.path()));
        assert!(native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Unavailable("packaged deploy".into())
        ));
    }

    /// The native build writes the executable before the manifest writer verifies the lift. A
    /// failed write leaves the previous manifest beside the new ELF, and Play must not accept it.
    #[test]
    fn a_failed_manifest_write_cannot_leave_a_playable_executable() {
        let root = TempDir::new("unverified-link");
        let (runtime_native, upstream, _) = fixture(root.path());
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(native_ready(root.path()));

        // A replacement ELF that the manifest does not name is not a verified link.
        write(
            &root.path().join(NATIVE_EXECUTABLE),
            &elf_with_build_id(b"new"),
        );
        assert!(!manifest_artifact_matches(
            root.path(),
            NATIVE_EXECUTABLE,
            NATIVE_MANIFEST_REL
        ));
        assert!(!native_ready(root.path()));
        assert!(!native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Unavailable("packaged deploy".into())
        ));

        // A successful writer binds the executable again.
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(native_ready(root.path()));
    }

    #[test]
    fn rejects_a_pe_artifact_and_a_missing_native_link() {
        let root = TempDir::new("notelf");
        let (runtime_native, upstream, _) = fixture(root.path());
        fs::write(root.path().join("xc2_boot"), b"MZ\x90\x00").unwrap();
        let error = write_manifest(root.path(), &runtime_native, &upstream).unwrap_err();
        assert!(error.contains("not an ELF"), "{error}");
        assert!(!root.path().join(NATIVE_MANIFEST_REL).exists());

        fs::write(root.path().join("xc2_boot"), elf_with_build_id(b"id")).unwrap();
        assert!(!native_ready(root.path()));
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(native_ready(root.path()));
    }

    #[test]
    fn abi_headers_must_agree_and_drive_the_signature() {
        let root = TempDir::new("abi");
        let (runtime_native, _, _) = fixture(root.path());
        let abi = native_abi(&runtime_native).unwrap();
        assert_eq!(abi["version"], 3);
        assert_eq!(abi["count"], 3);
        assert_eq!(abi["headers"]["nxrecomp/ctx.h"].as_str().unwrap().len(), 64);

        write(
            &runtime_native.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 4;\n",
        );
        let error = native_abi(&runtime_native).unwrap_err();
        assert!(error.contains("disagree"), "{error}");
    }

    #[test]
    fn python_json_sorted_matches_the_reference_separators() {
        let value = json!({"b": 1, "a": {"d": [1, 2], "c": "x"}});
        assert_eq!(
            python_json_sorted(&value),
            r#"{"a": {"c": "x", "d": [1, 2]}, "b": 1}"#
        );
    }

    #[test]
    fn native_build_probe_reports_each_missing_prerequisite() {
        let root = TempDir::new("probe");
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");

        assert_eq!(
            probe_native_build(false, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::UnsupportedHost)
        );
        assert_eq!(
            probe_native_build(true, root.path(), None).reason,
            Some(NativeBuildReason::MissingScript)
        );
        assert_eq!(
            probe_native_build(true, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::IncompleteLift)
        );

        let (_, _, _) = fixture(root.path());
        assert!(probe_native_build(true, root.path(), Some(&script)).available);

        fs::remove_file(root.path().join("build/exefs-patched/main")).unwrap();
        assert_eq!(
            probe_native_build(true, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::MissingPatchedExefs)
        );
    }

    /// A valid lift and a complete original ExeFS, with no `mods/` and no
    /// `build/exefs-patched`, are accepted as native link input.
    #[test]
    fn an_original_exefs_without_patched_staging_is_a_valid_native_link_input() {
        let root = TempDir::new("original-input");
        let (runtime_native, upstream, _) = fixture(root.path());
        // Turn the fixture into a clean Original install: the lift was produced from
        // `exefs/`, exactly as upstream `prepare_patched_exefs` does when no mod is active.
        let patched = root.path().join("build/exefs-patched");
        let vanilla = root.path().join("exefs");
        fs::create_dir_all(&vanilla).unwrap();
        for module in MODULES {
            fs::rename(patched.join(module), vanilla.join(module)).unwrap();
        }
        fs::remove_dir_all(&patched).unwrap();
        assert!(!root.path().join("mods").exists());
        assert!(!patched.exists());

        let payload = root.path().join("app");
        let sites = payload.join("xc2/sites");
        let lift = lift_inputs_hash(&payload, &vanilla, &sites);
        write(
            &root.path().join("build/install-manifest.json"),
            serde_json::to_vec(&json!({"version": 1, "lift": lift}))
                .unwrap()
                .as_slice(),
        );

        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");

        let capability = probe_native_build(true, root.path(), Some(&script));
        assert!(capability.available, "{}", capability.detail);
        assert!(native_lift_current(root.path()));
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, lift);
        assert!(native_ready(root.path()));
        assert!(native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Unavailable("packaged deploy".into())
        ));
    }

    /// Recompute and record the shared legacy lift entry for one explicit ExeFS tree.
    fn record_windows_lift(root: &Path, exefs: &Path) -> LiftInputs {
        let payload = root.join("app");
        let sites = payload.join("xc2/sites");
        let lift = lift_inputs_hash(&payload, exefs, &sites);
        write(
            &root.join("build/install-manifest.json"),
            serde_json::to_vec(&json!({"version": 1, "lift": lift}))
                .unwrap()
                .as_slice(),
        );
        lift
    }

    /// Move the fixture's modules into the original tree, give them bytes that differ from the
    /// fixture's patched copy, and remove the staging copy.
    fn make_original(root: &Path) -> LiftInputs {
        let patched = root.join("build/exefs-patched");
        let vanilla = root.join("exefs");
        fs::create_dir_all(&vanilla).unwrap();
        for module in MODULES {
            write(
                &vanilla.join(module),
                format!("original-{module}").as_bytes(),
            );
        }
        fs::remove_dir_all(&patched).unwrap();
        record_windows_lift(root, &vanilla)
    }

    /// Write an active staging copy with bytes that differ from the original modules.
    fn stage_patched(root: &Path, prefix: &str, active: bool) -> LiftInputs {
        let exefs = root.join("build/exefs-patched");
        for module in MODULES {
            write(&exefs.join(module), format!("{prefix}-{module}").as_bytes());
        }
        write(
            &exefs.join("m3_state.json"),
            if active {
                br#"{"active":true}"#.as_slice()
            } else {
                br#"{"active":false}"#.as_slice()
            },
        );
        record_windows_lift(root, &exefs)
    }

    #[test]
    fn an_original_install_with_an_empty_mods_directory_uses_the_original_exefs() {
        let root = TempDir::new("original-empty-mods");
        let (runtime_native, upstream, _) = fixture(root.path());
        fs::create_dir_all(root.path().join("mods")).unwrap();
        let lift = make_original(root.path());
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");

        let capability = probe_native_build(true, root.path(), Some(&script));
        assert!(capability.available, "{}", capability.detail);
        assert_eq!(native_lift(root.path()).unwrap(), lift);
        assert!(native_lift_current(root.path()));
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
    }

    #[test]
    fn switching_from_the_original_to_an_active_patch_selects_the_staging_copy() {
        let root = TempDir::new("original-to-patched");
        let (runtime_native, upstream, _) = fixture(root.path());
        make_original(root.path());
        fs::create_dir_all(root.path().join("mods/CodePatch/exefs")).unwrap();
        let lift = stage_patched(root.path(), "patched", true);

        let input = crate::setup::exefs_input::resolve(root.path()).unwrap();
        assert_eq!(
            input.kind,
            crate::setup::exefs_input::ExefsInputKind::Patched
        );
        assert_eq!(input.path, root.path().join("build/exefs-patched"));
        assert_eq!(
            crate::backend::effective_exefs(root.path()).path,
            input.path
        );
        assert_eq!(
            crate::setup::native_artifacts::exefs_for_prefill(root.path()),
            input.path
        );
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");
        assert!(
            probe_native_build(true, root.path(), Some(&script)).available,
            "the patched input must be linkable"
        );
        assert!(native_lift_current(root.path()));
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, lift);
    }

    #[test]
    fn switching_back_to_the_original_ignores_the_stale_patched_modules() {
        let root = TempDir::new("patched-to-original");
        let (runtime_native, upstream, _) = fixture(root.path());
        make_original(root.path());
        stage_patched(root.path(), "patched", true);
        // The player disables the code patch. The patcher records an inactive state and the
        // lift is re-run from the original modules; the old staging files stay on disk.
        stage_patched(root.path(), "stale", false);
        let lift = record_windows_lift(root.path(), &root.path().join("exefs"));

        let input = crate::setup::exefs_input::resolve(root.path()).unwrap();
        assert_eq!(
            input.kind,
            crate::setup::exefs_input::ExefsInputKind::Original
        );
        assert_eq!(input.path, root.path().join("exefs"));
        assert_eq!(
            crate::backend::effective_exefs(root.path()).path,
            input.path
        );
        assert_eq!(
            crate::setup::native_artifacts::exefs_for_prefill(root.path()),
            input.path
        );
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");
        assert!(probe_native_build(true, root.path(), Some(&script)).available);
        assert!(native_lift_current(root.path()));
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, lift);
        assert!(
            root.path().join("build/exefs-patched/main").is_file(),
            "the stale staging copy is left in place, never consumed"
        );
    }

    #[test]
    fn a_staging_copy_without_state_is_never_consumed_even_when_complete() {
        let root = TempDir::new("stale-no-state");
        let (runtime_native, upstream, _) = fixture(root.path());
        let lift = make_original(root.path());
        let stale = root.path().join("build/exefs-patched");
        for module in MODULES {
            write(&stale.join(module), format!("stale-{module}").as_bytes());
        }
        assert!(!stale.join("m3_state.json").exists());

        let input = crate::setup::exefs_input::resolve(root.path()).unwrap();
        assert_eq!(
            input.kind,
            crate::setup::exefs_input::ExefsInputKind::Original
        );
        assert!(native_lift_current(root.path()));
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, lift);
    }

    #[test]
    fn an_active_state_with_incomplete_staging_refuses_the_link() {
        let root = TempDir::new("active-incomplete");
        let (runtime_native, upstream, _) = fixture(root.path());
        let original_lift = make_original(root.path());
        let patched = root.path().join("build/exefs-patched");
        write(&patched.join("main"), b"patched-main");
        write(&patched.join("m3_state.json"), br#"{"active":true}"#);
        // Even a manifest entry that matches the original tree must not turn the missing patched
        // modules into an Original request.
        write(
            &root.path().join("build/install-manifest.json"),
            serde_json::to_vec(&json!({"version": 1, "lift": original_lift}))
                .unwrap()
                .as_slice(),
        );

        let error = crate::setup::exefs_input::resolve(root.path()).unwrap_err();
        assert!(error.contains("refusing to fall back"), "{error}");
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");
        let capability = probe_native_build(true, root.path(), Some(&script));
        assert_eq!(
            capability.reason,
            Some(NativeBuildReason::MissingPatchedExefs)
        );
        assert!(
            capability.detail.contains("refusing to fall back"),
            "{}",
            capability.detail
        );
        assert!(!native_lift_current(root.path()));
        let error = write_manifest(root.path(), &runtime_native, &upstream).unwrap_err();
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn a_recorded_patched_lift_is_stale_after_the_state_turns_original() {
        let root = TempDir::new("recorded-stale-patched");
        let (_, _, lift) = fixture(root.path());
        make_original(root.path());
        // The recorded lift still names the patched modules, while the state now records
        // Original. The resolver reads the original tree, so the fingerprints disagree and the
        // link is refused instead of reusing the stale modules.
        write(
            &root.path().join("build/install-manifest.json"),
            serde_json::to_vec(&json!({"version": 1, "lift": lift}))
                .unwrap()
                .as_slice(),
        );
        assert!(!root.path().join("build/exefs-patched").exists());
        assert!(!native_lift_current(root.path()));
    }

    #[test]
    fn repeated_setup_reuses_the_resolved_input_and_manifest() {
        let root = TempDir::new("repeat");
        let (runtime_native, upstream, lift) = fixture(root.path());
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");
        for _ in 0..2 {
            let capability = probe_native_build(true, root.path(), Some(&script));
            assert!(capability.available, "{}", capability.detail);
            let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
            assert_eq!(outcome.lift, lift);
        }
        assert!(native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Unavailable("packaged deploy".into())
        ));
    }

    #[test]
    fn lift_link_manifest_and_runtime_agree_on_the_exefs_input() {
        let root = TempDir::new("agreement");
        let (runtime_native, upstream, _) = fixture(root.path());
        let original = make_original(root.path());
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");

        let command = native_build_command(
            &script,
            root.path(),
            Path::new("/managed/python/bin/python3"),
            4,
        )
        .unwrap();
        let env: std::collections::BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("XC2_EXEFS").map(String::as_str),
            Some(root.path().join("exefs").to_string_lossy().as_ref())
        );
        assert_eq!(
            crate::backend::effective_exefs(root.path()).path,
            root.path().join("exefs")
        );
        assert_eq!(
            crate::setup::native_artifacts::exefs_for_prefill(root.path()),
            root.path().join("exefs")
        );
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, original);
        let native: Value =
            serde_json::from_slice(&fs::read(root.path().join(NATIVE_MANIFEST_REL)).unwrap())
                .unwrap();
        assert_eq!(native["lift"], serde_json::to_value(&original).unwrap());
    }

    /// The native build script and the standalone manifest writer must consume the same resolved
    /// ExeFS tree the Rust lift hash reads. A regression here silently links the wrong modules.
    #[test]
    fn the_xc2_scripts_consume_the_resolved_exefs_input() {
        let target = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/targets/xc2ns2/native");
        let shell = fs::read_to_string(target.join("build_native_boot.sh")).unwrap();
        assert!(shell.contains("XC2_EXEFS"), "the script names its input");
        assert!(
            shell.contains("--exefs \"$EXEFS\""),
            "the manifest writer receives the same tree"
        );
        assert!(
            shell.contains("ln -sfn \"$EXEFS/$m\""),
            "a switch between Original and a patch replaces the work links"
        );
        assert!(
            !shell.contains("ln -s \"$GAME/build/exefs-patched/$m\""),
            "the staging copy is not a hard-coded input"
        );

        let python = fs::read_to_string(target.join("write_native_manifest.py")).unwrap();
        assert!(
            python.contains("parser.add_argument(\"--exefs\", required=True"),
            "the writer requires the resolved tree"
        );
        assert!(
            python.contains("M.build_document("),
            "the writer delegates to the shared canonical writer"
        );
        let shared =
            fs::read_to_string(target.join("../../shared/native_manifest_lib.py")).unwrap();
        assert!(
            shared.contains("lift_inputs_hash(payload, exefs, sites"),
            "the writer hashes the tree it was given"
        );
        assert!(
            !shared.contains("exefs = install / \"build\" / \"exefs-patched\""),
            "the writer no longer guesses the staging copy"
        );
    }

    #[test]
    fn native_build_command_is_explicit_and_uses_the_install_root() {
        let root = TempDir::new("command");
        let (_, _, _) = fixture(root.path());
        let python = root.path().join("python-payload/bin/python3");
        let command = native_build_command(
            Path::new("/repo/runtime-native/targets/xc2ns2/native/build_native_boot.sh"),
            root.path(),
            &python,
            4,
        )
        .unwrap();
        assert_eq!(command.program, PathBuf::from("bash"));
        assert_eq!(
            command.args,
            vec!["/repo/runtime-native/targets/xc2ns2/native/build_native_boot.sh"]
        );
        assert_eq!(command.cwd, root.path());
        let env: std::collections::BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("XC2_INSTALL").map(String::as_str),
            Some(root.path().to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("XC2_EXEFS").map(String::as_str),
            Some(
                root.path()
                    .join("build/exefs-patched")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            env.get("XC2_PYTHON").map(String::as_str),
            Some(python.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("NXRT_LIFT_JOBS").map(String::as_str), Some("4"));
        assert_eq!(env.get("NXRT_BUILD_JOBS").map(String::as_str), Some("4"));
        // The script, the preparation helper and the identity resolver must all use the same
        // effective build directory. The command pins it for the child.
        match crate::setup::native_runtime::runtime_build_env() {
            Some(pair) => assert_eq!(env.get(&pair.0), Some(&pair.1)),
            None => assert!(!env.contains_key("NXRT_GFX_BUILD")),
        }
    }

    #[test]
    fn native_build_command_exports_the_resolved_python() {
        let root = TempDir::new("command-python");
        let (_, _, _) = fixture(root.path());
        let python = root.path().join("python-payload/bin/python3");
        let command = native_build_command(
            Path::new("/repo/runtime-native/targets/xc2ns2/native/build_native_boot.sh"),
            root.path(),
            &python,
            4,
        )
        .unwrap();
        let env: std::collections::BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("XC2_PYTHON").map(String::as_str),
            Some(python.to_string_lossy().as_ref())
        );
        let empty = native_build_command(
            Path::new("/repo/runtime-native/targets/xc2ns2/native/build_native_boot.sh"),
            root.path(),
            Path::new(""),
            4,
        )
        .unwrap();
        assert!(!empty.env.iter().any(|(key, _)| key == "XC2_PYTHON"));
    }

    #[test]
    fn elftype_is_reported_as_exec_or_dyn() {
        let root = TempDir::new("elftype");
        let exe = root.path().join("xc2_boot");
        write(&exe, &elf_with_build_id(b"id"));
        let identity = elf_identity(&exe).unwrap();
        assert_eq!(identity["elf_type"], "EXEC");
        assert_eq!(identity["machine"], 62);
    }

    /// The `nav_patch` entry must be byte-identical to the standalone Python writer's entry:
    /// `{"name": <file name>, "sha256": <sha256 of the file>}`, or `{}` when the patch is absent.
    /// The pinned sha256 is the value Python's `sha256_of` produces for the same bytes, so a drift
    /// in either the shape or the hashing fails here instead of silently decoupling the two writers.
    #[test]
    fn nav_patch_payload_matches_the_python_writers_entry() {
        let root = TempDir::new("nav-patch-shape");
        let runtime_native = root.path().join("runtime-native");
        // No patch file: the "no --nav-patch" entry is an empty object, not a missing key.
        assert_eq!(nav_patch_payload(&runtime_native), json!({}));

        let patch = runtime_native.join(NATIVE_NAV_PATCH_REL);
        write(&patch, b"nav patch v1\n");
        assert_eq!(
            nav_patch_payload(&runtime_native),
            json!({
                "name": "xc2_nav_overlay-ui-language.diff",
                "sha256": "ed43db60b5283f3f0b3be3f11595a15b4a042bb171d57ca9a6f8e3c47442ef85",
            })
        );
    }

    /// The maintained nav patch is compiled into the ELF, so a patch edit must change the
    /// recorded XC2 `link`. The manifest document carries the same entry so the recorded `link`
    /// can always be explained.
    #[test]
    fn the_nav_patch_changes_the_xc2_link_and_is_recorded_in_the_manifest() {
        let root = TempDir::new("nav-patch-link");
        let (runtime_native, upstream, _) = fixture(root.path());
        let patch = runtime_native.join(NATIVE_NAV_PATCH_REL);
        write(&patch, b"nav patch v1\n");
        let first = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(root.path().join(NATIVE_MANIFEST_REL)).unwrap())
                .unwrap();
        assert_eq!(
            manifest["nav_patch"]["name"],
            "xc2_nav_overlay-ui-language.diff"
        );
        assert_eq!(
            manifest["nav_patch"]["sha256"],
            "ed43db60b5283f3f0b3be3f11595a15b4a042bb171d57ca9a6f8e3c47442ef85"
        );

        write(&patch, b"nav patch v2\n");
        // A real relink produces a new executable; the writer's concurrent-archive guard compares
        // the closure only when the artifact is byte-identical, so emulate the relink here.
        write(
            &root.path().join("xc2_boot"),
            &elf_with_build_id(b"patch-v2"),
        );
        let second = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_ne!(
            first.link, second.link,
            "a nav-patch change must move the XC2 link fingerprint"
        );

        // Removing the patch is the same as the Python "no --nav-patch" mode: `{}` and a distinct
        // link from the patched build.
        fs::remove_file(&patch).unwrap();
        write(
            &root.path().join("xc2_boot"),
            &elf_with_build_id(b"no-patch"),
        );
        let third = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(root.path().join(NATIVE_MANIFEST_REL)).unwrap())
                .unwrap();
        assert_eq!(manifest["nav_patch"], json!({}));
        assert_ne!(third.link, first.link);
        assert_ne!(third.link, second.link);
    }

    /// Both writers must build the same payload dict. This pins the Rust hash for a fixed
    /// `{abi, stub, lift, nav_patch}` to the value Python's `json.dumps(sort_keys=True)` produces
    /// for it, so a change to the dict shape on either side is caught.
    #[test]
    fn the_xc2_link_payload_hash_matches_python_json_dumps() {
        let abi = json!({"version": 3, "sha256": "aa"});
        let lift = LiftInputs {
            tool: "test-tool".to_string(),
            modules: BTreeMap::new(),
        };
        // Python: sha256(json.dumps({"abi":{"version":3,"sha256":"aa"},"cpu":"x86_64+cx16",
        // "stub":"bb","lift":{"tool":"test-tool","modules":{}},"nav_patch":{}}, sort_keys=True)).
        let compiler = json!({"identity": "compiler-test"});
        assert_eq!(
            native_link_hash(&abi, "bb", &lift, &json!({}), &compiler),
            python_sha256_json(
                &json!({"abi": abi, "cpu": "x86_64+cx16", "stub": "bb", "lift": lift, "nav_patch": {}, "compiler": compiler})
            )
        );
        // Same payload with `nav_patch = {"name": ..., "sha256": "cc"}`.
        assert_eq!(
            native_link_hash(
                &abi,
                "bb",
                &lift,
                &json!({"name": "xc2_nav_overlay-ui-language.diff", "sha256": "cc"}),
                &compiler,
            ),
            python_sha256_json(
                &json!({"abi": abi, "cpu": "x86_64+cx16", "stub": "bb", "lift": lift, "nav_patch": {"name": "xc2_nav_overlay-ui-language.diff", "sha256": "cc"}, "compiler": compiler})
            )
        );
    }

    /// The XB2 closure must cover every tree that decides `xc2_boot`: shared runtime sources and
    /// headers, the XC2 game adapter, the maintained target patch, the build script and the
    /// archives it links. A fix in any of them has to move the fingerprint, or a runtime edit
    /// would keep reusing the stale executable.
    #[test]
    fn closure_covers_runtime_sources_target_patch_and_archives() {
        let root = TempDir::new("closure");
        let runtime_native = root.path().join("runtime-native");
        let upstream = root.path().join("upstream/xc2");
        let build = root.path().join("gfx-build");
        write(
            &runtime_native.join("src/gfx/nvn/nvn_gpl.cpp"),
            b"// runtime v1\n",
        );
        write(
            &runtime_native.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        );
        write(
            &runtime_native.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        );
        write(
            &runtime_native.join("games/xc2ns2/xc2ns2_core.cpp"),
            b"// adapter v1\n",
        );
        let target = runtime_native.join("targets/xc2ns2/native");
        for name in NATIVE_BOOT_TARGET_FILES {
            write(&target.join(name), format!("// {name} v1\n").as_bytes());
        }
        write(&target.join("patches/xc2_nav_overlay.diff"), b"patch v1\n");
        write(&upstream.join("src/xc2_boot.cpp"), b"// boot v1\n");
        for name in NATIVE_RUNTIME_ARCHIVES {
            write(&build.join(name), format!("archive {name} v1").as_bytes());
        }
        let baseline = native_closure_hash_in(&runtime_native, &upstream, Some(&build));

        // Each input class is independently able to move the closure.
        write(
            &runtime_native.join("src/gfx/nvn/nvn_gpl.cpp"),
            b"// runtime v2\n",
        );
        let after_runtime = native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(
            after_runtime, baseline,
            "a runtime source edit must move it"
        );
        write(
            &runtime_native.join("src/gfx/nvn/nvn_gpl.cpp"),
            b"// runtime v1\n",
        );

        write(&target.join("patches/xc2_nav_overlay.diff"), b"patch v2\n");
        assert_ne!(
            native_closure_hash_in(&runtime_native, &upstream, Some(&build)),
            baseline,
            "a maintained patch edit must move it"
        );
        write(&target.join("patches/xc2_nav_overlay.diff"), b"patch v1\n");

        write(&target.join("build_native_boot.sh"), b"// script v2\n");
        assert_ne!(
            native_closure_hash_in(&runtime_native, &upstream, Some(&build)),
            baseline,
            "a build-script change must move it"
        );
        write(
            &target.join("build_native_boot.sh"),
            b"// build_native_boot.sh v1\n",
        );

        write(&build.join("libnxrt_gfx.a"), b"archive libnxrt_gfx.a v2");
        assert_ne!(
            native_closure_hash_in(&runtime_native, &upstream, Some(&build)),
            baseline,
            "a linked archive replacement must move it"
        );
        write(&build.join("libnxrt_gfx.a"), b"archive libnxrt_gfx.a v1");

        assert_eq!(
            native_closure_hash_in(&runtime_native, &upstream, Some(&build)),
            baseline,
            "restoring the inputs must restore the fingerprint"
        );
    }

    /// The Rust closure list and the build script's `boot_sources` must name the same upstream
    /// translation units in the same relative form. A source added to one and not the other
    /// either disappears from the ELF or is hashed without being compiled.
    #[test]
    fn boot_source_list_matches_the_build_script() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/targets/xc2ns2/native/build_native_boot.sh");
        let text = fs::read_to_string(&script).expect("the XC2 boot script ships with the tree");
        let start = text
            .find("boot_sources() {")
            .expect("boot_sources function");
        let end = text[start..]
            .find("\n}")
            .map(|offset| start + offset)
            .expect("boot_sources closing line");
        let mut listed: Vec<String> = Vec::new();
        for line in text[start..end].lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("\"$UP/") {
                let rest = rest.trim_end_matches('\\').trim_end();
                listed.push(rest.trim_end_matches(['"', ',']).to_string());
            } else if line.starts_with("\"$NAV_SRC\"") {
                // The overlay is the generated copy of this upstream file.
                listed.push("xc2_nav_overlay.cpp".to_string());
            }
        }
        let mut expected: Vec<String> = NATIVE_BOOT_UPSTREAM_SOURCES
            .iter()
            .map(|name| name.to_string())
            .collect();
        listed.sort();
        expected.sort();
        assert_eq!(listed, expected);
        assert_eq!(listed.len(), 17);
    }

    /// The enhancement groups add four game-half translation units to `boot_sources`. The boot
    /// includes their headers and calls into them, so each one has to be part of the closure:
    /// an edit to any of them must force a relink instead of reusing an ELF that predates it.
    #[test]
    fn closure_covers_every_enhancement_game_half_source() {
        let root = TempDir::new("closure-game-half");
        let runtime_native = root.path().join("runtime-native");
        let upstream = root.path().join("upstream/xc2");
        for name in NATIVE_BOOT_UPSTREAM_SOURCES {
            write(
                &upstream.join("src").join(name),
                format!("// {name} v1\n").as_bytes(),
            );
        }
        let baseline = native_closure_hash_in(&runtime_native, &upstream, None);

        for name in [
            "xc2_game_state.cpp",
            "xc2_gfx_enhance.cpp",
            "xc2_toon_grad.cpp",
            "xc2_wardrobe.cpp",
        ] {
            write(
                &upstream.join("src").join(name),
                format!("// {name} v2\n").as_bytes(),
            );
            assert_ne!(
                native_closure_hash_in(&runtime_native, &upstream, None),
                baseline,
                "{name} must move the closure"
            );
            write(
                &upstream.join("src").join(name),
                format!("// {name} v1\n").as_bytes(),
            );
        }

        assert_eq!(
            native_closure_hash_in(&runtime_native, &upstream, None),
            baseline,
            "restoring the sources must restore the fingerprint"
        );
    }

    /// The manifest records the closure, and the reuse gate rejects a link whose stub or closure
    /// no longer matches. An older manifest without `closure` is rejected once and forces one
    /// relink instead of being trusted.
    #[test]
    fn manifest_closure_gates_reuse_and_missing_closure_forces_relink() {
        let root = TempDir::new("closure-gate");
        let (runtime_native, upstream, _) = fixture(root.path());
        write(&runtime_native.join("src/gfx/nvn/nvn_gpl.cpp"), b"// v1\n");
        write(
            &runtime_native.join("games/xc2ns2/xc2ns2_core.cpp"),
            b"// v1\n",
        );
        let identity = Xb2LinkIdentity::compute_in(
            &runtime_native,
            &upstream,
            Some(&root.path().join("runtime-native/build")),
        );
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(root.path().join(NATIVE_MANIFEST_REL)).unwrap())
                .unwrap();
        assert_eq!(manifest["closure"], json!(identity.closure));
        assert!(native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Current(identity.clone())
        ));
        // A packaged deploy has no sources to hash; the executable/manifest stay authoritative.
        assert!(native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Unavailable("packaged deploy".into())
        ));
        // A source-backed install whose identity cannot be recomputed must relink, never reuse.
        assert!(!native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Invalid("runtime sources unreadable".into())
        ));

        let mut stale_stub = identity.clone();
        stale_stub.stub = "stub-before-a-module-table-change".to_string();
        assert!(
            !native_link_reusable_with(root.path(), &LinkIdentityState::Current(stale_stub)),
            "a stub change must force a relink"
        );
        let mut stale_closure = identity.clone();
        stale_closure.closure = "closure-before-a-runtime-fix".to_string();
        assert!(
            !native_link_reusable_with(root.path(), &LinkIdentityState::Current(stale_closure)),
            "a runtime/boot/archive change must force a relink"
        );
        let mut stale_compiler = identity.clone();
        stale_compiler.compiler = "compiler-before-an-upgrade".to_string();
        assert!(
            !native_link_reusable_with(root.path(), &LinkIdentityState::Current(stale_compiler)),
            "a compiler identity change must force a relink"
        );

        // The writer refuses to describe an executable whose linked archives changed underneath
        // it (the same launcher-side half of the contract as XB3).
        write(&runtime_native.join("src/gfx/nvn/nvn_gpl.cpp"), b"// v2\n");
        let error = write_manifest(root.path(), &runtime_native, &upstream).unwrap_err();
        assert!(error.contains("runtime closure changed"), "{error}");

        // A manifest from an older launcher has no closure; it must not be trusted.
        fs::write(
            root.path().join(NATIVE_MANIFEST_REL),
            serde_json::to_vec(&json!({
                "version": 1,
                "link": "0123456789abcdef",
                "lift": manifest["lift"],
            }))
            .unwrap(),
        )
        .unwrap();
        let current = Xb2LinkIdentity::compute_in(
            &runtime_native,
            &upstream,
            Some(&root.path().join("runtime-native/build")),
        );
        assert!(!native_link_reusable_with(
            root.path(),
            &LinkIdentityState::Current(current)
        ));
    }
}
