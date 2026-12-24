// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows platform-seam regression tests.
//!
//! The fixture group checks the shared Windows roots, path safety, release selection, toolchain
//! resolution, command-line quoting, topology and update-decision contracts. The behavior group
//! exercises the filesystem, process and Windows-native planner with temporary directories.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::{GfxMode, LaunchRequest};
use launcher_core::game::GameKind;
use launcher_core::platform::dirs::{HostDirs, HostEnv, HostOverrides, KnownFolders};
use launcher_core::platform::fs::{
    validate_archive_entry, ArchiveEntryKind, HostFs, PathReject, SystemHostFs,
};
use launcher_core::platform::manifests::{
    discover_portable_package, PortablePackageState, WindowsInstallManifest, WindowsPackageManifest,
};
use launcher_core::platform::native_windows::{
    NativeWindowsBackend, NativeWindowsLayout, BACKEND_ID_STR,
};
use launcher_core::platform::persistence::{
    persist_windows_install_manifest, read_windows_install_manifest,
};
use launcher_core::platform::process::{quote_argument, render_windows_command_line};
use launcher_core::platform::text::parse_windows_command_line;
use launcher_core::platform::toolchain::{
    resolve_tool, sha256_bytes, verify_managed_toolchain, Candidate, HarnessFileEntry,
    HarnessManifestView, HostOs, ResolveRequest, SelectedTool, ToolEntry, ToolFormat, ToolKind,
    ToolResolveError, ToolSource, ToolchainManifest, ToolchainPackage, ToolchainTools,
    UpstreamIdentity, UpstreamPayloadCandidate, HARNESS_VERSION, PYTHON_VERSION,
    UPSTREAM_PACKAGE_NAME, UPSTREAM_PACKAGE_VERSION, ZIG_VERSION,
};
use launcher_core::platform::topology::resolve_for_host;
use launcher_core::platform::updates::{
    decide_update_swap, select_release_asset, ReleaseInfo, UpdateGiven,
};
use launcher_core::sched::{CacheGroup, CoreInfo, CpuSet, SchedPolicy, SchedState, Topology};
use launcher_core::version::LAUNCHER_PRODUCT_VERSION;
use serde_json::Value;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn data_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join("platform-windows")
        .join(name)
}

fn load_json(name: &str) -> Value {
    let bytes = fs::read(data_file(name)).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn temp_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-platform-windows-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn os(value: Option<&Value>) -> Option<OsString> {
    value.and_then(|value| value.as_str()).map(OsString::from)
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn check_roots() -> usize {
    let data = load_json("windows-roots-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let env_map = &case["env"];
        let known = &case["known"];
        let overrides = &case["overrides"];
        let appdata = os(env_map.get("APPDATA"));
        let local_appdata = os(env_map.get("LOCALAPPDATA"));
        let user_profile = os(env_map.get("USERPROFILE"));
        let known_roaming = os(known.get("RoamingAppData"));
        let known_local = os(known.get("LocalAppData"));
        let known_profile = os(known.get("Profile"));
        let config_override = os(overrides.get("XC2_LAUNCHER_CONFIG_DIR"));
        let data_override = os(overrides.get("XC2_LAUNCHER_DATA_DIR"));
        let cache_override = os(overrides.get("XC2_LAUNCHER_CACHE_DIR"));
        let state_override = os(overrides.get("XC2_LAUNCHER_STATE_DIR"));
        let env = HostEnv {
            appdata: appdata.as_deref(),
            local_appdata: local_appdata.as_deref(),
            user_profile: user_profile.as_deref(),
            known: KnownFolders {
                roaming_app_data: known_roaming.as_deref(),
                local_app_data: known_local.as_deref(),
                profile: known_profile.as_deref(),
            },
            overrides: HostOverrides {
                config_dir: config_override.as_deref(),
                data_dir: data_override.as_deref(),
                cache_dir: cache_override.as_deref(),
                state_dir: state_override.as_deref(),
            },
        };
        let name = case["name"].as_str().unwrap();
        let result = HostDirs::resolve_windows(&env);
        if let Some(expected_error) = case.get("expected_error") {
            let error = result.expect_err(&format!("{name}: expected error"));
            assert_eq!(error.reason(), expected_error.as_str().unwrap(), "{name}");
        } else {
            let dirs = result.unwrap_or_else(|error| panic!("{name}: {error}"));
            let expected = &case["expected"];
            let actual = |key: &str| -> String {
                match key {
                    "home" => path_text(&dirs.home),
                    "launcher_config" => path_text(&dirs.launcher_config()),
                    "launcher_data" => path_text(&dirs.launcher_data()),
                    "launcher_cache" => path_text(&dirs.launcher_cache()),
                    "launcher_state" => path_text(&dirs.launcher_state()),
                    "launcher_logs" => path_text(&dirs.launcher_logs()),
                    "tools_root" => path_text(&dirs.tools_root()),
                    "runtime_build_root" => path_text(&dirs.runtime_build_root()),
                    "shader_harness_root" => path_text(&dirs.shader_harness_root()),
                    "launcher_release_root" => path_text(&dirs.launcher_release_root()),
                    other => panic!("unknown expected root key {other}"),
                }
            };
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(actual(key), value.as_str().unwrap(), "{name}: {key}");
            }
            let expected_warnings: Vec<String> = case["warnings"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .map(|value| value.as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default();
            assert_eq!(
                dirs.warnings(),
                expected_warnings.as_slice(),
                "{name}: warnings"
            );
        }
    }
    println!("PASS roots ({} cases)", cases.len());
    cases.len()
}

fn check_paths() -> usize {
    let data = load_json("windows-path-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let entry = case["path"].as_str().unwrap();
        let existing: BTreeSet<String> = case["existing"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .map(|value| value.as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default();
        let kind = match case.get("entry_kind").and_then(Value::as_str) {
            Some("symlink") => ArchiveEntryKind::Symlink,
            Some("reparse") => ArchiveEntryKind::Reparse,
            _ => ArchiveEntryKind::File,
        };
        let got = validate_archive_entry(entry, &existing, kind);
        match case["expected"].as_str().unwrap() {
            "accept" => assert!(got.is_ok(), "{name}: unexpectedly rejected: {:?}", got),
            "reject" => {
                let expected_reason = case["reason"].as_str().unwrap();
                match got {
                    Ok(()) => panic!("{name}: expected reject {expected_reason}"),
                    Err(reason) => {
                        assert_eq!(reason.as_str(), expected_reason, "{name}");
                        assert_eq!(reason, PathReject::from_reason(expected_reason), "{name}");
                    }
                }
            }
            other => panic!("unknown path expectation {other}"),
        }
    }
    println!("PASS paths ({} cases)", cases.len());
    cases.len()
}

trait PathRejectExt {
    fn from_reason(reason: &str) -> PathReject;
}

impl PathRejectExt for PathReject {
    fn from_reason(reason: &str) -> PathReject {
        match reason {
            "empty_component" => PathReject::EmptyComponent,
            "control_char" => PathReject::ControlChar,
            "backslash" => PathReject::Backslash,
            "drive_or_colon" => PathReject::DriveOrColon,
            "absolute" => PathReject::Absolute,
            "dot_component" => PathReject::DotComponent,
            "trailing_dot_or_space" => PathReject::TrailingDotOrSpace,
            "reserved_name" => PathReject::ReservedName,
            "case_collision" => PathReject::CaseCollision,
            "reparse_point" => PathReject::ReparsePoint,
            other => panic!("unknown reject reason {other}"),
        }
    }
}

fn check_release_assets() -> usize {
    let data = load_json("windows-release-assets-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let release: ReleaseInfo = serde_json::from_value(case["release"].clone()).unwrap();
        let got = select_release_asset(
            case["host_os"].as_str().unwrap(),
            case["host_arch"].as_str().unwrap(),
            &release,
        );
        let expected = &case["expected"];
        match expected["outcome"].as_str().unwrap() {
            "select" => {
                let selected = got.unwrap_or_else(|error| panic!("{name}: {}", error.as_str()));
                assert_eq!(
                    selected.asset,
                    expected["asset"].as_str().unwrap(),
                    "{name}"
                );
                assert_eq!(
                    selected.version,
                    expected["version"].as_str().unwrap(),
                    "{name}"
                );
            }
            "reject" => match got {
                Ok(_) => panic!("{name}: expected reject"),
                Err(error) => assert_eq!(
                    error.as_str(),
                    expected["reason"].as_str().unwrap(),
                    "{name}"
                ),
            },
            other => panic!("unknown release outcome {other}"),
        }
    }
    println!("PASS release-assets ({} cases)", cases.len());
    cases.len()
}

fn parse_candidate(value: &Value) -> Option<Candidate> {
    let object = value.as_object()?;
    let format = match object.get("format")?.as_str()? {
        "pe" => ToolFormat::Pe,
        "elf" => ToolFormat::Elf,
        other => panic!("unknown format {other}"),
    };
    let verified = object
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(Candidate { format, verified })
}

fn check_toolchain_resolution() -> usize {
    let data = load_json("windows-toolchain-resolution-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let explicit = case.get("explicit").and_then(parse_candidate);
        let managed = case.get("managed").and_then(parse_candidate);
        let launcher_bundle = case.get("launcher_bundle").and_then(parse_candidate);
        let upstream_payload = case.get("upstream_payload").and_then(|value| {
            let object = value.as_object()?;
            let identity = match object.get("identity")?.as_str()? {
                "current" => UpstreamIdentity::Current,
                "supported_older" => UpstreamIdentity::SupportedOlder,
                _ => UpstreamIdentity::Unknown,
            };
            let format = match object.get("format")?.as_str()? {
                "pe" => ToolFormat::Pe,
                "elf" => ToolFormat::Elf,
                other => panic!("unknown upstream format {other}"),
            };
            Some(UpstreamPayloadCandidate {
                identity,
                version: object.get("version")?.as_str()?.to_string(),
                format,
                verified: object
                    .get("verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        });
        let host = match case["host_os"].as_str().unwrap() {
            "windows" => HostOs::Windows,
            "linux" => HostOs::Linux,
            other => panic!("unknown host {other}"),
        };
        let kind = match case["kind"].as_str().unwrap() {
            "tool" => ToolKind::Tool,
            "harness" => ToolKind::Harness,
            other => panic!("unknown kind {other}"),
        };
        let request = ResolveRequest {
            kind: Some(kind),
            host: Some(host),
            explicit,
            managed,
            upstream_payload,
            launcher_bundle,
            system_path_present: case
                .get("system_path_present")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            proton_fallback_requested: case
                .get("proton_fallback_requested")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            proton_available: case
                .get("proton_available")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let got = resolve_tool(&request);
        let expected = &case["expected"];
        match expected["outcome"].as_str().unwrap() {
            "select" => {
                let selected: SelectedTool =
                    got.unwrap_or_else(|error| panic!("{name}: {}", error.as_str()));
                let source = match expected["source"].as_str().unwrap() {
                    "explicit" => ToolSource::Explicit,
                    "managed" => ToolSource::Managed,
                    "upstream_payload" => ToolSource::UpstreamPayload,
                    "launcher_bundle" => ToolSource::LauncherBundle,
                    other => panic!("unknown source {other}"),
                };
                assert_eq!(selected.source, source, "{name}");
                assert_eq!(
                    selected.format.as_str(),
                    expected["format"].as_str().unwrap(),
                    "{name}"
                );
            }
            "error" => match got {
                Ok(selected) => panic!("{name}: expected error, got {:?}", selected),
                Err(error) => assert_eq!(
                    error.as_str(),
                    expected["reason"].as_str().unwrap(),
                    "{name}"
                ),
            },
            other => panic!("unknown toolchain outcome {other}"),
        }
        let _ = ToolResolveError::MissingTool;
    }
    println!("PASS toolchain-resolution ({} cases)", cases.len());
    cases.len()
}

fn check_arg_quoting() -> usize {
    let data = load_json("windows-arg-quoting-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let args: Vec<String> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        let quoted: Vec<String> = args.iter().map(|arg| quote_argument(arg)).collect();
        let expected: Vec<String> = case["expected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        assert_eq!(quoted, expected, "{name}: quoted");
        let line = render_windows_command_line("program", &args);
        let mut expected_round_trip = vec!["program".to_string()];
        expected_round_trip.extend(args.clone());
        assert_eq!(
            parse_windows_command_line(&line),
            expected_round_trip,
            "{name}: round trip"
        );
    }
    println!("PASS arg-quoting ({} cases)", cases.len());
    cases.len()
}

fn parse_cpu_set(text: &str) -> CpuSet {
    CpuSet::from_list(text).unwrap()
}

fn make_topology(kind: &str) -> Topology {
    let mut online = CpuSet::default();
    let mut cores = Vec::new();
    let mut l3_groups = Vec::new();
    match kind {
        "x3d_like" | "swapped" | "high_cpu" => {
            for cpu in 0..32_u32 {
                online.insert(cpu);
            }
            if kind == "high_cpu" {
                for cpu in 64..72_u32 {
                    online.insert(cpu);
                }
            }
            for core in 0..16_i64 {
                let mut cpus = CpuSet::default();
                cpus.insert(core as u32);
                cpus.insert(core as u32 + 16);
                cores.push(CoreInfo {
                    package_id: 0,
                    core_id: core,
                    cpus,
                });
            }
            if kind == "high_cpu" {
                for (offset, cpu) in (64..72_u32).enumerate() {
                    let mut cpus = CpuSet::default();
                    cpus.insert(cpu);
                    cores.push(CoreInfo {
                        package_id: 0,
                        core_id: 100 + offset as i64,
                        cpus,
                    });
                }
            }
            let rich = if kind == "swapped" {
                parse_cpu_set("0-7,16-23")
            } else {
                let mut set = parse_cpu_set("0-7,16-23");
                if kind == "high_cpu" {
                    for cpu in 64..72_u32 {
                        set.insert(cpu);
                    }
                }
                set
            };
            if kind == "swapped" {
                l3_groups.push(CacheGroup {
                    size_bytes: 32 * 1024 * 1024,
                    cpus: parse_cpu_set("0-7,16-23"),
                });
                l3_groups.push(CacheGroup {
                    size_bytes: 96 * 1024 * 1024,
                    cpus: parse_cpu_set("8-15,24-31"),
                });
            } else {
                l3_groups.push(CacheGroup {
                    size_bytes: 96 * 1024 * 1024,
                    cpus: rich,
                });
                l3_groups.push(CacheGroup {
                    size_bytes: 32 * 1024 * 1024,
                    cpus: parse_cpu_set("8-15,24-31"),
                });
            }
        }
        "single_l3" => {
            for cpu in 0..8_u32 {
                online.insert(cpu);
                let mut cpus = CpuSet::default();
                cpus.insert(cpu);
                cores.push(CoreInfo {
                    package_id: 0,
                    core_id: cpu as i64,
                    cpus,
                });
            }
            l3_groups.push(CacheGroup {
                size_bytes: 32 * 1024 * 1024,
                cpus: online.clone(),
            });
        }
        "symmetric" => {
            for cpu in 0..16_u32 {
                online.insert(cpu);
                let mut cpus = CpuSet::default();
                cpus.insert(cpu);
                cores.push(CoreInfo {
                    package_id: 0,
                    core_id: cpu as i64,
                    cpus,
                });
            }
            l3_groups.push(CacheGroup {
                size_bytes: 32 * 1024 * 1024,
                cpus: parse_cpu_set("0-7"),
            });
            l3_groups.push(CacheGroup {
                size_bytes: 32 * 1024 * 1024,
                cpus: parse_cpu_set("8-15"),
            });
        }
        other => panic!("unknown topology preset {other}"),
    }
    Topology {
        affinity: online.clone(),
        allowed: online.clone(),
        online,
        cpuset: None,
        cores,
        l3_groups,
        vendor: Some(String::new()),
        notes: Vec::new(),
    }
}

fn check_topology() -> usize {
    let data = load_json("windows-topology-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let policy = match case["policy"].as_str().unwrap() {
            "default" => SchedPolicy::Default,
            "cache-rich" => SchedPolicy::CacheRich,
            "standard" => SchedPolicy::Standard,
            other => panic!("unknown policy {other}"),
        };
        let mut topology = make_topology(case["topology"].as_str().unwrap());
        topology.vendor = Some(case["vendor"].as_str().unwrap().to_string());
        if let Some(allowed) = case.get("allowed").and_then(Value::as_str) {
            topology.allowed = parse_cpu_set(allowed);
            topology.affinity = topology.allowed.clone();
        }
        let resolution = resolve_for_host(
            policy,
            &topology,
            case["min_cpus"].as_u64().unwrap() as usize,
            case["windows_groups"].as_u64().unwrap() as u32,
        );
        let expected = &case["expected"];
        match expected["state"].as_str().unwrap() {
            "default" => assert!(matches!(resolution.state, SchedState::Default), "{name}"),
            "mask" => match &resolution.state {
                SchedState::Mask { cpus, hex, .. } => {
                    assert_eq!(hex.as_str(), expected["hex"].as_str().unwrap(), "{name}");
                    if let Some(expected_cpus) = expected.get("cpus").and_then(Value::as_str) {
                        assert_eq!(cpus.to_list(), expected_cpus, "{name}");
                    }
                }
                other => panic!("{name}: expected mask, got {other:?}"),
            },
            "unsupported" => match &resolution.state {
                SchedState::Unsupported { reason } => {
                    let needle = expected["reason_contains"].as_str().unwrap();
                    assert!(
                        reason
                            .to_ascii_lowercase()
                            .contains(&needle.to_ascii_lowercase()),
                        "{name}: reason {reason:?} missing {needle:?}"
                    );
                }
                other => panic!("{name}: expected unsupported, got {other:?}"),
            },
            other => panic!("unknown topology state {other}"),
        }
    }
    println!("PASS topology ({} cases)", cases.len());
    cases.len()
}

fn check_update_swap() -> usize {
    let data = load_json("windows-update-swap-cases.json");
    let cases = data["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let given: UpdateGiven = serde_json::from_value(case["given"].clone()).unwrap();
        let decision = decide_update_swap(case["request"].as_str().unwrap(), &given);
        let expected = &case["expected"];
        assert_eq!(
            decision.outcome,
            expected["outcome"].as_str().unwrap(),
            "{name}"
        );
        if let Some(reason) = expected.get("reason").and_then(Value::as_str) {
            assert_eq!(decision.reason.as_deref(), Some(reason), "{name}");
        }
        if let Some(value) = expected.get("mutates_running_exe").and_then(Value::as_bool) {
            assert_eq!(decision.mutates_running_exe, value, "{name}");
        }
        if expected.get("preserves_game_install").is_some() {
            assert!(decision.preserves_game_install, "{name}");
        }
        if expected.get("preserves_user_data").is_some() {
            assert!(decision.preserves_user_data, "{name}");
        }
        if let Some(value) = expected.get("retains_previous").and_then(Value::as_bool) {
            assert_eq!(decision.retains_previous, Some(value), "{name}");
        }
        if let Some(target) = expected.get("target_matches").and_then(Value::as_str) {
            assert_eq!(decision.target_matches.as_deref(), Some(target), "{name}");
        }
    }
    println!("PASS update-swap ({} cases)", cases.len());
    cases.len()
}

fn check_manifests() -> usize {
    // Install manifest.
    let install_bytes = fs::read(data_file("windows-install-manifest.example.json")).unwrap();
    let install = WindowsInstallManifest::parse(&install_bytes).unwrap();
    assert_eq!(install.version, 1);
    assert_eq!(install.target, "native-windows");
    assert_eq!(install.game, "xb2");
    assert_eq!(install.lift.modules.len(), 7);
    assert_eq!(install.runtime.dll.format, "PE32+");
    assert!(!install.artifact.high_entropy_va);

    // Toolchain manifest.
    let toolchain_bytes = fs::read(data_file("windows-toolchain-manifest.example.json")).unwrap();
    let toolchain = ToolchainManifest::parse(&toolchain_bytes).unwrap();
    assert_eq!(toolchain.target, "win-x64");
    assert_eq!(toolchain.package.version, "0.4.0");
    assert_eq!(toolchain.tools.python.version, "3.13.17");
    assert_eq!(toolchain.tools.zig.version, "0.17.0");
    let mut broken = toolchain.clone();
    broken.tools.zig.licenses.clear();
    assert!(broken.validate().is_err());

    // Harness manifest.
    let harness_bytes =
        fs::read(data_file("windows-harness-manifest.win-x64.example.json")).unwrap();
    let harness = HarnessManifestView::parse(&harness_bytes).unwrap();
    harness.validate_for_host(HostOs::Windows).unwrap();
    assert_eq!(harness.version, HARNESS_VERSION);
    assert_eq!(harness.executable, "spirv_harness.exe");
    assert_eq!(harness.files.len(), 7);
    assert!(harness.validate_for_host(HostOs::Linux).is_err());
    let mut with_pdb = harness.clone();
    with_pdb.files.push(HarnessFileEntry {
        path: "spirv_harness.pdb".into(),
        size: 1,
        sha256: "1".repeat(64),
    });
    assert!(with_pdb.validate_for_host(HostOs::Windows).is_err());

    // Package manifest.
    let package_bytes = fs::read(data_file("windows-package-manifest.example.json")).unwrap();
    let package = WindowsPackageManifest::parse(&package_bytes).unwrap();
    assert_eq!(package.version, LAUNCHER_PRODUCT_VERSION);
    assert_eq!(package.platform, "windows-x86_64");
    assert_eq!(package.shader_harness.source_digest, harness.source_digest);

    println!("PASS manifests (4 files)");
    4
}

#[test]
fn p32_r2_fixture_baseline_matches_the_implementation() {
    let total = check_roots()
        + check_paths()
        + check_release_assets()
        + check_toolchain_resolution()
        + check_arg_quoting()
        + check_topology()
        + check_update_swap()
        + check_manifests();
    assert_eq!(total, 114);
}

fn minimal_pe(machine: u16, subsystem: u16, dll_char: u16, dll: bool) -> Vec<u8> {
    let mut bytes = vec![0_u8; 0x200];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    bytes[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
    bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
    bytes[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
    let characteristics: u16 = if dll { 0x2000 | 0x0022 } else { 0x0022 };
    bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
    let optional = coff + 20;
    bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
    bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
    bytes[optional + 70..optional + 72].copy_from_slice(&dll_char.to_le_bytes());
    bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
    let section = optional + 240;
    bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes
}

fn manifest_game_name(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xb2",
        GameKind::Xc3 => "xb3",
        GameKind::Xc1 => "xb1",
        GameKind::Xcx => "xbx",
    }
}

fn title_prefix(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xc2",
        GameKind::Xc3 => "xc3",
        GameKind::Xc1 => "xc1",
        GameKind::Xcx => "xcx",
    }
}

fn ready_windows_install(root: &Path) -> (NativeWindowsLayout, WindowsInstallManifest) {
    ready_windows_install_for(root, GameKind::Xc2)
}

fn ready_windows_install_for(
    root: &Path,
    game: GameKind,
) -> (NativeWindowsLayout, WindowsInstallManifest) {
    let profile = game.profile();
    let prefix = title_prefix(game);
    let layout = NativeWindowsLayout::for_game(game, root);
    fs::create_dir_all(&layout.exefs).unwrap();
    for module in profile.modules {
        fs::write(layout.exefs.join(module), format!("module-{module}")).unwrap();
    }
    fs::create_dir_all(&layout.romfs).unwrap();
    match profile.romfs_archive {
        Some(archive) => {
            fs::write(layout.romfs.join(archive), b"archive").unwrap();
        }
        None => {
            fs::create_dir_all(layout.romfs.join("map")).unwrap();
            fs::write(layout.romfs.join("map").join("ma01a.wilay"), b"map").unwrap();
        }
    }
    let sites = root.join("app").join("xc2").join("sites");
    fs::create_dir_all(&sites).unwrap();
    for module in profile.modules {
        fs::write(
            sites.join(format!("sites-{module}.txt")),
            format!("{module}-sites"),
        )
        .unwrap();
    }
    fs::create_dir_all(root.join("app/tools/python/Lib/site-packages/nxrecomp")).unwrap();
    fs::write(
        root.join("app/tools/python/Lib/site-packages/nxrecomp/__init__.py"),
        b"# nxrecomp\n",
    )
    .unwrap();
    let lift = launcher_core::setup::native_artifacts::lift_inputs_hash(
        &root.join("app"),
        &layout.exefs,
        &sites,
    );
    let lift_root = root.join("build").join("lift");
    for module in profile.modules {
        let dir = lift_root.join(module);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("module_{module}.cpp")), b"// lifted\n").unwrap();
    }
    fs::create_dir_all(&layout.build_dir).unwrap();
    fs::write(
        root.join("build").join("install-manifest.json"),
        serde_json::json!({"version": 1, "lift": lift, "link": "3".repeat(64)}).to_string(),
    )
    .unwrap();

    let executable_bytes = minimal_pe(0x8664, 3, 0, false);
    fs::write(&layout.executable, &executable_bytes).unwrap();
    let dll_bytes = minimal_pe(0x8664, 2, 0, true);
    fs::write(root.join(format!("{prefix}_rt.dll")), &dll_bytes).unwrap();
    let lib_bytes = b"import-library";
    let map_bytes = b"sanitized map";
    fs::create_dir_all(root.join("runtime")).unwrap();
    fs::write(root.join(format!("runtime/{prefix}_rt.lib")), lib_bytes).unwrap();
    fs::write(root.join(format!("runtime/{prefix}_rt.map")), map_bytes).unwrap();

    let mut modules = BTreeMap::new();
    for module in profile.modules {
        modules.insert(
            (*module).to_string(),
            lift.modules.get(*module).cloned().unwrap_or_default(),
        );
    }
    let manifest = WindowsInstallManifest {
        version: 1,
        target: "native-windows".into(),
        game: manifest_game_name(game).into(),
        lift: launcher_core::platform::manifests::LiftSection {
            tool: lift.tool.clone(),
            modules,
        },
        link: "3".repeat(64),
        abi: launcher_core::platform::manifests::AbiSection {
            source: "nxrecomp_headers".into(),
            version: 3,
            k_abi_version: 3,
            headers: BTreeMap::from([("nxrt/abi.h".to_string(), "4".repeat(64))]),
            count: 1,
            sha256: "7".repeat(64),
        },
        cpu: "x86_64+cx16".into(),
        stub: "8".repeat(64),
        closure: "9".repeat(64),
        runtime: launcher_core::platform::manifests::RuntimeSection {
            dll: launcher_core::platform::manifests::RuntimeDll {
                path: format!("{prefix}_rt.dll"),
                size: dll_bytes.len() as u64,
                sha256: sha256_bytes(&dll_bytes),
                machine: "0x8664".into(),
                format: "PE32+".into(),
                exports_sha256: "a".repeat(64),
                build_stamp: Some("test-stamp".into()),
            },
            import_lib: launcher_core::platform::manifests::RuntimeImportLib {
                path: format!("runtime/{prefix}_rt.lib"),
                sha256: sha256_bytes(lib_bytes),
            },
            map: Some(launcher_core::platform::manifests::RuntimeMap {
                path: format!("runtime/{prefix}_rt.map"),
                sha256: sha256_bytes(map_bytes),
                sanitized: true,
            }),
            abi_version: 3,
            runtime_dlls: vec![format!("{prefix}_rt.dll")],
            exports: vec![
                format!("{prefix}_rt_set_modules"),
                format!("{prefix}_rt_main"),
                format!("{prefix}_rt_build_stamp"),
            ],
        },
        artifact: launcher_core::platform::manifests::ArtifactSection {
            path: format!("{}.exe", profile.executable),
            format: "PE32+".into(),
            machine: "0x8664".into(),
            subsystem: "console".into(),
            high_entropy_va: false,
            size: executable_bytes.len() as u64,
            sha256: sha256_bytes(&executable_bytes),
        },
        lift_reused_from: Some("build/install-manifest.json".into()),
        executable_link: None,
        package: None,
    };
    (layout, manifest)
}

fn write_verified_harness(directory: &Path, executable_bytes: &[u8]) -> PathBuf {
    fs::create_dir_all(directory).unwrap();
    fs::write(directory.join("spirv_harness.exe"), executable_bytes).unwrap();
    let manifest = HarnessManifestView {
        schema: 1,
        contract: 1,
        version: HARNESS_VERSION.into(),
        source_digest: "c".repeat(64),
        sdk: None,
        build_profile: None,
        framework: Some("net10.0".into()),
        runtime_identifier: "win-x64".into(),
        ryubing_commit: None,
        executable: "spirv_harness.exe".into(),
        executable_sha256: sha256_bytes(executable_bytes),
        files: vec![HarnessFileEntry {
            path: "spirv_harness.exe".into(),
            size: executable_bytes.len() as u64,
            sha256: sha256_bytes(executable_bytes),
        }],
    };
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    directory.join("spirv_harness.exe")
}

#[test]
fn native_windows_planner_validates_and_plans_without_proton_leakage() {
    let root = temp_dir("native-windows");
    let (layout, manifest) = ready_windows_install(&root);
    let path = persist_windows_install_manifest(&SystemHostFs, &root, &manifest)
        .expect("manifest persistence");
    assert_eq!(path, layout.manifest);
    let read_back = read_windows_install_manifest(&root).unwrap();
    assert_eq!(read_back.link, manifest.link);
    manifest.verify_on_disk(&root).unwrap();

    let backend = NativeWindowsBackend::new();
    let target = layout.launch_target();
    let capability = backend.capability(&target);
    assert!(
        capability.available,
        "capability should be available: {:?}",
        capability.reason
    );

    let mut request = LaunchRequest {
        session_stamp: Some(42),
        gfx: GfxMode::Window,
        ..LaunchRequest::default()
    };
    request
        .extra_env
        .insert("WINEPREFIX".into(), "C:\\bogus\\pfx".into());
    request
        .extra_env
        .insert("PROTONPATH".into(), "C:\\bogus\\proton".into());
    request
        .extra_env
        .insert("XC2_SHADER_HARNESS".into(), "C:\\bogus\\elf".into());
    let plan = backend.plan(&target, &request).unwrap();
    assert_eq!(plan.backend, BACKEND_ID_STR);
    assert!(plan.program.ends_with("xc2_boot.exe"));
    assert_eq!(plan.cwd, root);
    assert_eq!(plan.args[0], "--exefs");
    assert_eq!(plan.args[1], path_text(&layout.exefs));
    assert_eq!(
        &plan.args[2..4],
        &["--link".to_string(), "host".to_string()]
    );
    assert_eq!(plan.args[4], "--gfx");
    assert_eq!(plan.args[5], "window");
    assert_eq!(plan.args[6], "--log");
    assert_eq!(plan.env["NXRT_FS_SAVE_DIR"], path_text(&layout.save));
    // The native Windows plan serves `<install>/romfs`, the same content root Setup ingest,
    // nxrt.ini and shader preparation use; the Proton `game/romfs-301` mount is not used.
    assert_eq!(plan.env["NXRT_FS_ROMFS"], path_text(&layout.romfs));
    assert_ne!(plan.env["NXRT_FS_ROMFS"], path_text(&layout.romfs_mount));
    assert_eq!(plan.env["NXRT_FS_MODS"], path_text(&root.join("mods")));
    assert!(!plan.env.contains_key("NXRT_AOC_DIR"));
    assert!(!plan.env.contains_key("NXRT_NVN_SHADER_HARNESS"));
    // No POSIX loader variable reaches a Windows process, even when a shared launch.env or the
    // caller's extra environment carries one.
    assert!(!plan.env.contains_key("LD_LIBRARY_PATH"));
    assert!(!plan.env.contains_key("LD_PRELOAD"));
    assert!(!plan.env.contains_key("WINEPREFIX"));
    assert!(!plan.env.contains_key("PROTONPATH"));
    assert!(!plan.env.contains_key("XC2_SHADER_HARNESS"));
    assert!(plan.env_remove.iter().any(|key| key == "LD_LIBRARY_PATH"));

    let mut safe = request;
    safe.safe_mode = true;
    let safe_plan = backend.plan(&target, &safe).unwrap();
    assert_eq!(safe_plan.env["NXRT_FS_MODS"], "__safe_mode_no_mods__");

    // An ELF executable is rejected instead of being treated as a Windows PE.
    fs::write(&layout.executable, b"\x7fELF\x02\x01\x01\x00rest").unwrap();
    let rejected = backend.capability(&target);
    assert!(!rejected.available);
    assert!(rejected.reason.unwrap().contains("PE"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn windows_plan_serves_install_romfs_for_every_title() {
    let backend = NativeWindowsBackend::new();
    for game in GameKind::ALL {
        let root = temp_dir(&format!("title-{game}"));
        let (layout, manifest) = ready_windows_install_for(&root, game);
        persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
        let target = layout.launch_target();
        assert_eq!(target.romfs, layout.romfs, "{game}");
        let capability = backend.capability(&target);
        assert!(capability.available, "{game}: {:?}", capability.reason);
        let plan = backend
            .plan(
                &target,
                &LaunchRequest {
                    session_stamp: Some(7),
                    ..LaunchRequest::default()
                },
            )
            .unwrap_or_else(|error| panic!("{game}: {error}"));
        assert_eq!(
            plan.env.get("NXRT_FS_ROMFS").map(String::as_str),
            Some(path_text(&layout.romfs).as_str()),
            "{game}"
        );
        assert_ne!(
            plan.env.get("NXRT_FS_ROMFS").map(String::as_str),
            Some(path_text(&layout.romfs_mount).as_str()),
            "{game}"
        );
        assert_eq!(
            plan.args[1],
            path_text(&layout.exefs),
            "{game}: original ExeFS is passed"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn windows_plan_rejects_missing_or_mismatched_content_before_launch() {
    let backend = NativeWindowsBackend::new();
    let request = LaunchRequest {
        session_stamp: Some(11),
        ..LaunchRequest::default()
    };

    // Missing RomFS folder.
    let root = temp_dir("content-romfs-missing");
    let (layout, manifest) = ready_windows_install(&root);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    fs::remove_dir_all(&layout.romfs).unwrap();
    let capability = backend.capability(&layout.launch_target());
    assert!(!capability.available);
    let reason = capability.reason.unwrap();
    assert!(reason.contains(&path_text(&layout.romfs)), "{reason}");
    assert!(reason.contains("Setup ingest"), "{reason}");
    let error = backend
        .plan(&layout.launch_target(), &request)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&path_text(&layout.romfs)), "{error}");
    let _ = fs::remove_dir_all(root);

    // RomFS directory without the required profile archive.
    let root = temp_dir("content-archive-missing");
    let (layout, manifest) = ready_windows_install(&root);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    let archive = root.join("romfs/bf2.ard");
    fs::remove_file(&archive).unwrap();
    let reason = backend
        .capability(&layout.launch_target())
        .reason
        .expect("missing archive must be unavailable");
    assert!(reason.contains(&path_text(&archive)), "{reason}");
    assert!(reason.contains("Setup ingest"), "{reason}");
    let plan_error = backend
        .plan(&layout.launch_target(), &request)
        .unwrap_err()
        .to_string();
    assert!(plan_error.contains(&path_text(&archive)), "{plan_error}");
    let _ = fs::remove_dir_all(root);

    // XB1 has no archive; an empty RomFS folder is refused.
    let root = temp_dir("content-xb1-empty");
    let (layout, manifest) = ready_windows_install_for(&root, GameKind::Xc1);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    fs::remove_dir_all(&layout.romfs).unwrap();
    fs::create_dir_all(&layout.romfs).unwrap();
    let reason = backend
        .capability(&layout.launch_target())
        .reason
        .expect("empty XB1 RomFS must be unavailable");
    assert!(reason.contains(&path_text(&layout.romfs)), "{reason}");
    assert!(reason.contains("empty"), "{reason}");
    let _ = fs::remove_dir_all(root);

    // Missing ExeFS module names the module and the ingest step.
    let root = temp_dir("content-exefs-module");
    let (layout, manifest) = ready_windows_install(&root);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    fs::remove_file(layout.exefs.join("sdk")).unwrap();
    let reason = backend
        .capability(&layout.launch_target())
        .reason
        .expect("missing ExeFS module must be unavailable");
    assert!(reason.contains("sdk"), "{reason}");
    assert!(reason.contains("Setup ingest"), "{reason}");
    let plan_error = backend
        .plan(&layout.launch_target(), &request)
        .unwrap_err()
        .to_string();
    assert!(plan_error.contains("sdk"), "{plan_error}");
    let _ = fs::remove_dir_all(root);

    // An active staged patch whose module is missing is an error, never a fallback to vanilla.
    let root = temp_dir("content-patch-active");
    let (layout, manifest) = ready_windows_install(&root);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    let patched = root.join("build/exefs-patched");
    fs::create_dir_all(&patched).unwrap();
    for module in GameKind::Xc2.profile().modules {
        if *module != "sdk" {
            fs::write(patched.join(module), format!("patched-{module}")).unwrap();
        }
    }
    fs::write(patched.join("m3_state.json"), br#"{"active":true}"#).unwrap();
    let reason = backend
        .capability(&layout.launch_target())
        .reason
        .expect("incomplete active staged ExeFS must be unavailable");
    assert!(reason.contains("refusing to fall back"), "{reason}");
    assert!(reason.contains("sdk"), "{reason}");
    // Once the staged copy is complete and the lift/link records match it, the plan passes that
    // same patched directory.
    fs::write(patched.join("sdk"), b"patched-sdk").unwrap();
    let app = root.join("app");
    let sites = app.join("xc2/sites");
    let patched_lift =
        launcher_core::setup::native_artifacts::lift_inputs_hash(&app, &patched, &sites);
    fs::write(
        root.join("build/install-manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "lift": patched_lift,
            "link": "3".repeat(64),
        }))
        .unwrap(),
    )
    .unwrap();
    let mut relifted = manifest.clone();
    let mut modules = BTreeMap::new();
    for module in GameKind::Xc2.profile().modules {
        modules.insert(
            (*module).to_string(),
            patched_lift
                .modules
                .get(*module)
                .cloned()
                .unwrap_or_default(),
        );
    }
    relifted.lift = launcher_core::platform::manifests::LiftSection {
        tool: patched_lift.tool.clone(),
        modules,
    };
    persist_windows_install_manifest(&SystemHostFs, &root, &relifted).unwrap();
    let capability = backend.capability(&layout.launch_target());
    assert!(capability.available, "{:?}", capability.reason);
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert_eq!(plan.args[1], path_text(&patched));
    let _ = fs::remove_dir_all(root);

    // Manifest game and executable must agree.
    let root = temp_dir("content-game-mismatch");
    let (layout, manifest) = ready_windows_install(&root);
    let mut wrong = manifest.clone();
    wrong.artifact.path = "xc3_boot.exe".into();
    persist_windows_install_manifest(&SystemHostFs, &root, &wrong).unwrap();
    let reason = backend
        .capability(&layout.launch_target())
        .reason
        .expect("manifest/executable mismatch must be unavailable");
    assert!(reason.contains("do not match"), "{reason}");
    assert!(reason.contains("xc3_boot.exe"), "{reason}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn windows_plan_resolves_title_aoc_and_excludes_the_ns2_pack() {
    let backend = NativeWindowsBackend::new();
    let request = LaunchRequest {
        session_stamp: Some(13),
        ..LaunchRequest::default()
    };

    // XB2: only the NS2 upgrade pack is present -> no DLC is exposed.
    let root = temp_dir("aoc-xb2-ns2");
    let (layout, manifest) = ready_windows_install(&root);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    let ns2 = root.join("nup_dump/dlc/0100E95004039062/romfs");
    fs::create_dir_all(&ns2).unwrap();
    fs::write(ns2.join("bf2.ard"), b"upgrade").unwrap();
    assert_eq!(
        launcher_core::platform::native_windows::windows_aoc_dir(&root, GameKind::Xc2),
        None
    );
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert!(!plan.env.contains_key("NXRT_AOC_DIR"));

    // A raw DLC folder with a direct add-on is exposed; after linking it into game/dlc-301 the
    // normalized view wins.
    let addon = root.join("dlc/0100e95004038000/romfs");
    fs::create_dir_all(&addon).unwrap();
    fs::write(addon.join("bf2.ard"), b"dlc").unwrap();
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert_eq!(
        plan.env.get("NXRT_AOC_DIR").map(String::as_str),
        Some(path_text(&root.join("dlc")).as_str())
    );
    let normalized = root.join("game/dlc-301/0100e95004038000/romfs");
    fs::create_dir_all(normalized.parent().unwrap()).unwrap();
    SystemHostFs.link_dir(&addon, &normalized).unwrap();
    assert_eq!(
        launcher_core::platform::native_windows::windows_aoc_dir(&root, GameKind::Xc2),
        Some(root.join("game/dlc-301"))
    );
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert_eq!(
        plan.env.get("NXRT_AOC_DIR").map(String::as_str),
        Some(path_text(&root.join("game/dlc-301")).as_str())
    );
    let _ = fs::remove_dir_all(root);

    // XB3, XB1 DE and XBX use the same title helpers as Native Linux.
    for (game, game_dir) in [
        (GameKind::Xc3, "xc3"),
        (GameKind::Xc1, "xc1"),
        (GameKind::Xcx, "xcx"),
    ] {
        let root = temp_dir(&format!("aoc-{game_dir}"));
        let (layout, manifest) = ready_windows_install_for(&root, game);
        persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
        let dlc = root.join("nup_dump/dlc");
        fs::create_dir_all(dlc.join("0100000000000001/romfs")).unwrap();
        assert_eq!(
            launcher_core::platform::native_windows::windows_aoc_dir(&root, game),
            Some(dlc.clone()),
            "{game}"
        );
        let plan = backend.plan(&layout.launch_target(), &request).unwrap();
        assert_eq!(
            plan.env.get("NXRT_AOC_DIR").map(String::as_str),
            Some(path_text(&dlc).as_str()),
            "{game}"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn windows_plan_uses_only_a_verified_shader_harness() {
    let backend = NativeWindowsBackend::new();
    let root = temp_dir("play-harness");
    let (layout, manifest) = ready_windows_install(&root);
    persist_windows_install_manifest(&SystemHostFs, &root, &manifest).unwrap();
    let request = LaunchRequest {
        session_stamp: Some(17),
        ..LaunchRequest::default()
    };
    let harness_dir = root.join("work/native-windows/harness");
    let exe_bytes = minimal_pe(0x8664, 3, 0, false);
    let exe = write_verified_harness(&harness_dir, &exe_bytes);
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert_eq!(
        plan.env.get("NXRT_NVN_SHADER_HARNESS").map(String::as_str),
        Some(path_text(&exe).as_str())
    );

    // A tampered executable (wrong hash) is ignored.
    fs::write(&exe, b"MZtampered").unwrap();
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert!(!plan.env.contains_key("NXRT_NVN_SHADER_HARNESS"));

    // A missing file is ignored.
    let _ = fs::remove_file(&exe);
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert!(!plan.env.contains_key("NXRT_NVN_SHADER_HARNESS"));

    // A manifest-consistent ELF is still not a Windows harness.
    let elf = b"\x7fELF\x02\x01\x01\x00rest";
    write_verified_harness(&harness_dir, elf);
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert!(!plan.env.contains_key("NXRT_NVN_SHADER_HARNESS"));

    // The launcher bundle beside the launcher directory is a verified fallback.
    fs::remove_dir_all(&harness_dir).unwrap();
    let bundle_dir = root.join("share/shader-harness");
    let bundle_exe = write_verified_harness(&bundle_dir, &exe_bytes);
    let plan = backend.plan(&layout.launch_target(), &request).unwrap();
    assert_eq!(
        plan.env.get("NXRT_NVN_SHADER_HARNESS").map(String::as_str),
        Some(path_text(&bundle_exe).as_str())
    );
    let _ = fs::remove_dir_all(root);
}

fn write_relative(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn portable_package_discovery_verifies_files_and_rejects_tampering() {
    let root = temp_dir("package");
    let launcher_pe = minimal_pe(0x8664, 3, 0, false);
    write_relative(&root, "xenoblade-launcher.exe", &launcher_pe);
    let archive = b"harness-archive";
    write_relative(
        &root,
        "share/shader-harness/spirv-harness-win-x64-0.3.6-p18.zip",
        archive,
    );
    let harness_pe = minimal_pe(0x8664, 3, 0, false);
    let harness_manifest = HarnessManifestView {
        schema: 1,
        contract: 1,
        version: HARNESS_VERSION.into(),
        source_digest: "c78985e789904fbb0e1df0e4b9488cbef0da24ca0b956758347f1e9db8821345".into(),
        sdk: None,
        build_profile: None,
        framework: Some("net10.0".into()),
        runtime_identifier: "win-x64".into(),
        ryubing_commit: None,
        executable: "spirv_harness.exe".into(),
        executable_sha256: sha256_bytes(&harness_pe),
        files: vec![HarnessFileEntry {
            path: "spirv_harness.exe".into(),
            size: harness_pe.len() as u64,
            sha256: sha256_bytes(&harness_pe),
        }],
    };
    let harness_manifest_bytes = serde_json::to_vec(&harness_manifest).unwrap();
    write_relative(
        &root,
        "share/shader-harness/manifest.json",
        &harness_manifest_bytes,
    );
    fs::create_dir_all(root.join("share/runtime-native")).unwrap();
    fs::write(root.join("share/runtime-native/runtime.cpp"), b"source").unwrap();

    let mut package_bytes = fs::read(data_file("windows-package-manifest.example.json")).unwrap();
    let mut package: WindowsPackageManifest = serde_json::from_slice(&package_bytes).unwrap();
    package.launcher.sha256 = sha256_bytes(&launcher_pe);
    package.shader_harness.archive_sha256 = sha256_bytes(archive);
    package.shader_harness.manifest_sha256 = sha256_bytes(&harness_manifest_bytes);
    for (title, entry) in package.windows_runtime.titles.iter_mut() {
        let dll = minimal_pe(0x8664, 2, 0, true);
        write_relative(&root, &entry.dll, &dll);
        let import_lib = format!("{title} import library");
        write_relative(&root, &entry.import_lib, import_lib.as_bytes());
        let map = format!("{title} sanitized map");
        write_relative(&root, &entry.map, map.as_bytes());
        entry.dll_sha256 = sha256_bytes(&dll);
        entry.import_lib_sha256 = sha256_bytes(import_lib.as_bytes());
        entry.map_sha256 = sha256_bytes(map.as_bytes());
    }
    let license = b"GPL-3.0-or-later";
    write_relative(&root, "licenses/LICENSE", license);
    let third_party = b"third-party notices";
    write_relative(&root, "licenses/THIRD_PARTY_NOTICES.md", third_party);
    fs::create_dir_all(root.join("licenses/shader-harness")).unwrap();
    write_relative(&root, "licenses/runtime-native/LICENSE", b"runtime licence");
    write_relative(
        &root,
        "licenses/runtime-native/THIRD_PARTY_NOTICES.md",
        b"runtime notices",
    );
    write_relative(
        &root,
        "licenses/runtime-native/CODECS_NOTE.md",
        b"codec notices",
    );
    package.notices.license.sha256 = sha256_bytes(license);
    package.notices.third_party.sha256 = sha256_bytes(third_party);
    package_bytes = serde_json::to_vec_pretty(&package).unwrap();
    write_relative(&root, "manifest.json", &package_bytes);

    package.verify_on_disk(&root).unwrap();
    assert!(discover_portable_package(&root).is_portable());
    fs::write(root.join("xenoblade-launcher.exe"), b"MZtampered").unwrap();
    match discover_portable_package(&root) {
        PortablePackageState::ManualReplaceRequired(reason) => assert!(!reason.is_empty()),
        PortablePackageState::Portable(_) => panic!("tampered launcher must not be portable"),
    }
    let missing = temp_dir("package-missing");
    assert!(matches!(
        discover_portable_package(&missing),
        PortablePackageState::ManualReplaceRequired(_)
    ));
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(missing);
}

#[test]
fn managed_toolchain_root_verification_fails_closed() {
    let root = temp_dir("managed-tools");
    let pe = minimal_pe(0x8664, 3, 0, false);
    write_relative(&root, "python/python.exe", &pe);
    write_relative(&root, "build/zig/zig.exe", &pe);
    write_relative(&root, "python/LICENSE.txt", b"PSF");
    write_relative(&root, "build/zig/LICENSE", b"MIT");
    let manifest = ToolchainManifest {
        schema: 1,
        target: "win-x64".into(),
        source: "test".into(),
        package: ToolchainPackage {
            name: UPSTREAM_PACKAGE_NAME.into(),
            version: UPSTREAM_PACKAGE_VERSION.into(),
            sha256: "a".repeat(64),
        },
        tools: ToolchainTools {
            python: ToolEntry {
                path: "python/python.exe".into(),
                version: PYTHON_VERSION.into(),
                format: "pe".into(),
                size: pe.len() as u64,
                sha256: sha256_bytes(&pe),
                required_imports: Vec::new(),
                licenses: vec!["python/LICENSE.txt".into()],
            },
            zig: ToolEntry {
                path: "build/zig/zig.exe".into(),
                version: ZIG_VERSION.into(),
                format: "pe".into(),
                size: pe.len() as u64,
                sha256: sha256_bytes(&pe),
                required_imports: Vec::new(),
                licenses: vec!["build/zig/LICENSE".into()],
            },
        },
        license_notes: vec!["Zig is MIT".into(), "Python is PSF-2.0".into()],
    };
    write_relative(
        &root,
        "toolchain.json",
        &serde_json::to_vec_pretty(&manifest).unwrap(),
    );
    let verified = verify_managed_toolchain(&root).unwrap();
    assert_eq!(verified.python, root.join("python/python.exe"));
    assert_eq!(verified.zig, root.join("build/zig/zig.exe"));

    fs::write(root.join("build/zig/zig.exe"), b"tampered").unwrap();
    assert!(verify_managed_toolchain(&root).is_err());
    fs::remove_file(root.join("build/zig/LICENSE")).unwrap();
    fs::write(root.join("build/zig/zig.exe"), &pe).unwrap();
    assert!(verify_managed_toolchain(&root).is_err());

    write_relative(&root, "build/zig/LICENSE", b"MIT");
    let mut traversal = manifest.clone();
    traversal.tools.zig.path = "../zig.exe".into();
    write_relative(
        &root,
        "toolchain.json",
        &serde_json::to_vec_pretty(&traversal).unwrap(),
    );
    assert!(verify_managed_toolchain(&root).is_err());

    let elf = b"\x7fELF\x02\x01\x01\x00rest";
    let mut wrong_format = manifest;
    wrong_format.tools.zig.path = "build/zig/zig.exe".into();
    wrong_format.tools.zig.size = elf.len() as u64;
    wrong_format.tools.zig.sha256 = sha256_bytes(elf);
    write_relative(&root, "build/zig/zig.exe", elf);
    write_relative(
        &root,
        "toolchain.json",
        &serde_json::to_vec_pretty(&wrong_format).unwrap(),
    );
    assert!(verify_managed_toolchain(&root).is_err());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn tool_and_harness_file_verification_fails_closed() {
    let root = temp_dir("tool-verify");
    let pe = minimal_pe(0x8664, 3, 0, false);
    let tool = root.join("tool.exe");
    fs::write(&tool, &pe).unwrap();
    let expected = sha256_bytes(&pe);
    launcher_core::platform::toolchain::verify_tool_file(
        &tool,
        pe.len() as u64,
        &expected,
        ToolFormat::Pe,
    )
    .unwrap();
    assert!(launcher_core::platform::toolchain::verify_tool_file(
        &tool,
        pe.len() as u64,
        &"0".repeat(64),
        ToolFormat::Pe,
    )
    .is_err());
    assert!(launcher_core::platform::toolchain::verify_tool_file(
        &tool,
        pe.len() as u64,
        &expected,
        ToolFormat::Elf,
    )
    .is_err());
    let elf = b"\x7fELF\x02\x01\x01\x00rest";
    fs::write(&tool, elf).unwrap();
    assert!(launcher_core::platform::toolchain::verify_tool_file(
        &tool,
        elf.len() as u64,
        &sha256_bytes(elf),
        ToolFormat::Pe,
    )
    .is_err());

    let harness_dir = root.join("harness");
    fs::create_dir_all(&harness_dir).unwrap();
    let executable = minimal_pe(0x8664, 3, 0, false);
    fs::write(harness_dir.join("spirv_harness.exe"), &executable).unwrap();
    fs::write(harness_dir.join("spirv_harness.dll"), b"managed").unwrap();
    let manifest = HarnessManifestView {
        schema: 1,
        contract: 1,
        version: HARNESS_VERSION.into(),
        source_digest: "c".repeat(64),
        sdk: None,
        build_profile: None,
        framework: Some("net10.0".into()),
        runtime_identifier: "win-x64".into(),
        ryubing_commit: None,
        executable: "spirv_harness.exe".into(),
        executable_sha256: sha256_bytes(&executable),
        files: vec![
            HarnessFileEntry {
                path: "spirv_harness.exe".into(),
                size: executable.len() as u64,
                sha256: sha256_bytes(&executable),
            },
            HarnessFileEntry {
                path: "spirv_harness.dll".into(),
                size: 7,
                sha256: sha256_bytes(b"managed"),
            },
        ],
    };
    manifest
        .verify_directory(&harness_dir, HostOs::Windows)
        .unwrap();
    fs::write(harness_dir.join("spirv_harness.dll"), b"tampered").unwrap();
    assert!(manifest
        .verify_directory(&harness_dir, HostOs::Windows)
        .is_err());
    let _ = fs::remove_dir_all(root);
}
