// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic Windows package update-invalidation regression suite.
//!
//! Each fixture prepares a complete native Windows installation from one synthetic package, then
//! replaces package files (overlay-style and full replacement) and runs the same Re-Setup path the
//! launcher uses. No Windows host, VM, Wine, game instance or retail data is required: the
//! command runner fabricates the compiler, linker, lift driver and shader pipeline results the
//! way the existing hermetic fixtures do.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::LaunchRequest;
use launcher_core::game::GameKind;
use launcher_core::platform::manifests::{
    NoticedDigest, NoticedPath, PackageHarness, PackageLauncher, PackageNotices,
    PackagePythonPayload, PackageRuntimeSources, PackageRuntimeTitle, PackageToolchain,
    PackageWindowsRuntime, PackageZig, RuntimeNativeNotices, WindowsInstallManifest,
    WindowsPackageManifest, NATIVE_WINDOWS_MANIFEST_REL,
};
use launcher_core::platform::native_windows::{NativeWindowsBackend, NativeWindowsLayout};
use launcher_core::platform::persistence::read_windows_install_manifest;
use launcher_core::platform::toolchain::{sha256_bytes, HarnessFileEntry, HarnessManifestView};
use launcher_core::setup::native_artifacts::file_fingerprint;
use launcher_core::setup::native_link::{
    AdapterCommand, CommandOutput, CommandRunner, NativeLinuxSetup,
};
use launcher_core::setup::native_windows::{
    lift_complete, link_current, package_stale_detail, package_translator_identity,
    recover_windows_install_manifest, shader_readiness, shaders_complete, title_game_dir,
    title_prefix, NativeWindowsSetup, WindowsSetupPaths, WINDOWS_APP_REL, WINDOWS_LINK_RECORD_REL,
};
use launcher_core::setup::{
    run_manifest_update, CancelToken, GameInput, SetupMode, SetupOrchestrator, SetupRequest,
    SetupRunOptions, SetupRunState, StepRunState,
};
use launcher_core::version::LAUNCHER_PRODUCT_VERSION;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-windows-update-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn sha256_file(path: &Path) -> String {
    sha256_bytes(&fs::read(path).unwrap())
}

fn arg_after(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

fn tree_digest(root: &Path) -> String {
    fn walk(base: &Path, dir: &Path, rows: &mut Vec<(String, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_symlink() {
                continue;
            }
            if path.is_dir() {
                walk(base, &path, rows);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                rows.push((rel, sha256_file(&path)));
            }
        }
    }
    let mut rows = Vec::new();
    walk(root, root, &mut rows);
    rows.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut text = String::new();
    for (rel, digest) in rows {
        text.push_str(&format!("{digest}  {rel}\n"));
    }
    sha256_bytes(text.as_bytes())
}

fn minimal_pe(subsystem: u16, high_entropy: bool, dll: bool) -> Vec<u8> {
    let mut bytes = vec![0_u8; 0x200];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    bytes[coff..coff + 2].copy_from_slice(&0x8664_u16.to_le_bytes());
    bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
    bytes[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
    let characteristics: u16 = if dll { 0x2000 | 0x0022 } else { 0x0022 };
    bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
    let optional = coff + 20;
    bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
    bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
    let dll_char = if high_entropy { 0x8160_u16 } else { 0x8140_u16 };
    bytes[optional + 70..optional + 72].copy_from_slice(&dll_char.to_le_bytes());
    bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
    let section = optional + 240;
    bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes
}

fn pe_with_marker(subsystem: u16, dll: bool, marker: &str) -> Vec<u8> {
    let mut bytes = minimal_pe(subsystem, false, dll);
    bytes.extend_from_slice(marker.as_bytes());
    bytes
}

fn coff_object(seed: &str) -> Vec<u8> {
    let mut bytes = vec![0_u8; 64];
    bytes[0..2].copy_from_slice(&0x8664_u16.to_le_bytes());
    bytes[2..4].copy_from_slice(&1_u16.to_le_bytes());
    let digest = sha256_bytes(seed.as_bytes());
    bytes[20..52].copy_from_slice(&digest.as_bytes()[..32]);
    bytes
}

fn archive_member(name: &str, data: &[u8]) -> Vec<u8> {
    let mut header = [b' '; 60];
    let name_bytes = name.as_bytes();
    header[..name_bytes.len().min(15)].copy_from_slice(&name_bytes[..name_bytes.len().min(15)]);
    header[16..28].copy_from_slice(b"0           ");
    header[28..34].copy_from_slice(b"0     ");
    header[34..40].copy_from_slice(b"0     ");
    header[40..48].copy_from_slice(b"100644  ");
    let size = format!("{:<10}", data.len());
    header[48..58].copy_from_slice(size.as_bytes());
    header[58..60].copy_from_slice(b"`\n");
    let mut out = header.to_vec();
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(b'\n');
    }
    out
}

fn build_import_library(prefix: &str, exports: &[String]) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    out.extend_from_slice(&archive_member("/", &[0_u8; 8]));
    for name in exports {
        let mut data = vec![0_u8; 20];
        data[2..4].copy_from_slice(&0xffff_u16.to_le_bytes());
        data[4..6].copy_from_slice(&0_u16.to_le_bytes());
        data[6..8].copy_from_slice(&0x8664_u16.to_le_bytes());
        let size = 20 + name.len() + 1 + 12 + 1 + 4;
        data[12..16].copy_from_slice(&(size as u32).to_le_bytes());
        data.extend_from_slice(name.as_bytes());
        data.push(0);
        data.extend_from_slice(format!("{prefix}_rt.dll\0").as_bytes());
        data.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&archive_member(&format!("{prefix}_rt.dll/"), &data));
    }
    out
}

fn nso_module(build_id: &str, module: &str) -> Vec<u8> {
    let mut bytes = vec![0_u8; 0x100];
    bytes[..4].copy_from_slice(b"NSO0");
    for index in 0..20 {
        bytes[0x40 + index] =
            u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap_or(0);
    }
    bytes.extend_from_slice(module.as_bytes());
    bytes
}

fn target_dir(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xc2ns2",
        GameKind::Xc3 => "xc3ns2",
        GameKind::Xc1 => "xc1de",
        GameKind::Xcx => "xcxns2",
    }
}

fn game_from_manifest_name(name: &str) -> Option<GameKind> {
    match name {
        "xb2" => Some(GameKind::Xc2),
        "xb3" => Some(GameKind::Xc3),
        "xb1" => Some(GameKind::Xc1),
        "xbx" => Some(GameKind::Xcx),
        _ => None,
    }
}

#[derive(Clone)]
struct Variant {
    site_main: String,
    dll_marker: String,
    map_marker: String,
    header_text: String,
    runtime_marker: String,
    harness_source: String,
    harness_marker: String,
    build_cache_script: String,
    payload_extra: bool,
    launcher_marker: String,
}

impl Default for Variant {
    fn default() -> Self {
        Self {
            site_main: "0x1000 main-hook v1\n".into(),
            dll_marker: "dll-v1".into(),
            map_marker: "map-v1".into(),
            header_text: "#pragma once\n#define LIFTED_HEADER_VALUES 1\n".into(),
            runtime_marker: "boot-source-v1".into(),
            harness_source: "harness-source-v1".into(),
            harness_marker: "harness-v1".into(),
            build_cache_script: "# build_cache v1\n".into(),
            payload_extra: false,
            launcher_marker: "launcher-v1".into(),
        }
    }
}

fn build_harness(package_root: &Path, variant: &Variant) -> PackageHarness {
    let dir = package_root.join("share/shader-harness");
    fs::create_dir_all(&dir).unwrap();
    let exe = pe_with_marker(3, false, &variant.harness_marker);
    let data = format!("data-{}\n", variant.harness_marker).into_bytes();
    let archive = dir.join("spirv-harness-win-x64-0.3.6-p18.zip");
    let file = fs::File::create(&archive).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    writer
        .start_file("dist/spirv_harness.exe", options)
        .unwrap();
    writer.write_all(&exe).unwrap();
    writer.start_file("dist/data.bin", options).unwrap();
    writer.write_all(&data).unwrap();
    writer.finish().unwrap();
    let manifest = HarnessManifestView {
        schema: 1,
        contract: 1,
        version: launcher_core::toolchain::HARNESS_VERSION.into(),
        source_digest: sha256_bytes(variant.harness_source.as_bytes()),
        sdk: None,
        build_profile: None,
        framework: None,
        runtime_identifier: "win-x64".into(),
        ryubing_commit: None,
        executable: "spirv_harness.exe".into(),
        executable_sha256: sha256_bytes(&exe),
        files: vec![
            HarnessFileEntry {
                path: "spirv_harness.exe".into(),
                size: exe.len() as u64,
                sha256: sha256_bytes(&exe),
            },
            HarnessFileEntry {
                path: "data.bin".into(),
                size: data.len() as u64,
                sha256: sha256_bytes(&data),
            },
        ],
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    write(&dir.join("manifest.json"), &manifest_bytes);
    PackageHarness {
        version: manifest.version.clone(),
        contract: 1,
        archive: "share/shader-harness/spirv-harness-win-x64-0.3.6-p18.zip".into(),
        archive_sha256: sha256_file(&archive),
        manifest: "share/shader-harness/manifest.json".into(),
        manifest_sha256: sha256_bytes(&manifest_bytes),
        source_digest: manifest.source_digest.clone(),
        runtime_identifier: manifest.runtime_identifier.clone(),
        executable: manifest.executable.clone(),
    }
}

fn build_python_payload(package_root: &Path, game: GameKind, extra: bool) -> PackagePythonPayload {
    let archive_dir = package_root.join("share/python-payload");
    fs::create_dir_all(&archive_dir).unwrap();
    let archive = archive_dir.join("python-payload-win-x64-3.13.18.zip");
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert(
        "licenses/PYTHON-PSF.txt".into(),
        b"Python Software Foundation License\n".to_vec(),
    );
    files.insert(
        "tools/python/python.exe".into(),
        pe_with_marker(3, false, "python-v1"),
    );
    files.insert(
        "tools/python/Lib/site-packages/nxrecomp/__init__.py".into(),
        b"# nxrecomp v1\n".to_vec(),
    );
    if extra {
        files.insert(
            "tools/python/Lib/site-packages/nxrecomp/extra.py".into(),
            b"# payload update marker\n".to_vec(),
        );
    }
    files.insert(
        format!(
            "tools/python/Lib/site-packages/games/{}/config.py",
            title_game_dir(game)
        ),
        b"GAME = 'fixture'\n".to_vec(),
    );
    let manifest_files: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, bytes)| {
            serde_json::json!({
                "path": path,
                "size": bytes.len() as u64,
                "sha256": sha256_bytes(bytes),
            })
        })
        .collect();
    let total: u64 = files.values().map(|bytes| bytes.len() as u64).sum();
    let manifest = serde_json::json!({
        "schema": 1,
        "kind": "managed-python-payload",
        "version": "3.13.18",
        "platform": "windows-x86_64",
        "machine": "x86_64",
        "bits": 64,
        "abi": "cp313-win_amd64",
        "files": manifest_files,
        "file_count": files.len(),
        "total_bytes": total,
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    write(&archive_dir.join("manifest.json"), &manifest_bytes);
    files.insert("manifest.json".into(), manifest_bytes.clone());

    let file = fs::File::create(&archive).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    for (path, bytes) in &files {
        writer
            .start_file(format!("python-payload-win-x64-3.13.18/{path}"), options)
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();

    let mut rows: Vec<(String, String)> = files
        .iter()
        .map(|(path, bytes)| (path.clone(), sha256_bytes(bytes)))
        .collect();
    rows.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut text = String::new();
    for (path, digest) in &rows {
        text.push_str(&format!("{digest}  {path}\n"));
    }
    let tree_digest = sha256_bytes(text.as_bytes());
    let licenses: Vec<_> = files
        .iter()
        .filter(|(path, _)| path.starts_with("licenses/"))
        .map(|(path, bytes)| {
            (
                path.strip_prefix("licenses/").unwrap().to_string(),
                sha256_bytes(bytes),
            )
        })
        .collect();
    let mut licenses = licenses;
    licenses.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut license_text = String::new();
    for (path, digest) in &licenses {
        license_text.push_str(&format!("{digest}  {path}\n"));
    }
    PackagePythonPayload {
        version: "3.13.18".into(),
        abi: "cp313-win_amd64".into(),
        archive: "share/python-payload/python-payload-win-x64-3.13.18.zip".into(),
        archive_sha256: sha256_file(&archive),
        archive_size: fs::metadata(&archive).unwrap().len(),
        manifest: "share/python-payload/manifest.json".into(),
        manifest_sha256: sha256_bytes(&manifest_bytes),
        tree_digest,
        licenses_digest: sha256_bytes(license_text.as_bytes()),
    }
}

fn write_runtime_sources(package_root: &Path, game: GameKind, variant: &Variant) {
    let root = package_root.join("share/runtime-native");
    write(
        &root.join("recomp/include/nxrecomp/ctx.h"),
        b"#define NXRECOMP_ABI_VERSION 3\n",
    );
    write(
        &root.join("include/nxrt/abi.h"),
        b"constexpr uint32_t kAbiVersion = 3;\n",
    );
    write(
        &root.join("include/nxrt/lifted_header.h"),
        variant.header_text.as_bytes(),
    );
    write(
        &root.join("src/runtime_marker.txt"),
        variant.runtime_marker.as_bytes(),
    );
    write(
        &root
            .join("targets")
            .join(target_dir(game))
            .join("native/games")
            .join(title_game_dir(game))
            .join("config.py"),
        b"GAME = 'fixture'\n",
    );
    write(
        &root.join("vendor/xc2/tools/shader/cache/build_cache.py"),
        variant.build_cache_script.as_bytes(),
    );
    write(
        &root.join("vendor/xc2/tools/shader/cache/extract_embedded.py"),
        b"# extract_embedded v1\n",
    );
    write(
        &root.join("vendor/xc2/tools/shader/cache/ard_index.py"),
        b"# ard_index v1\n",
    );
    write(
        &root.join("vendor/xc2/tools/shader/patch_ds_samplers.py"),
        b"# patch_ds_samplers v1\n",
    );
    write(
        &root.join("tools/pbr/workbench_server.py"),
        b"print('workbench')\n",
    );
    let sites = root
        .join("targets")
        .join(target_dir(game))
        .join("native/sites");
    for module in game.profile().modules {
        let text = if *module == "main" {
            variant.site_main.clone()
        } else {
            format!("0x2000 {module}-site v1\n")
        };
        write(&sites.join(format!("sites-{module}.txt")), text);
    }
}

fn write_runtime_binaries(
    package_root: &Path,
    variants: &BTreeMap<&'static str, Variant>,
    prefix: &str,
    exports: &[String],
) -> (String, String, String) {
    let dir = package_root.join("share/windows-runtime");
    fs::create_dir_all(&dir).unwrap();
    let variant = variants.get(prefix).unwrap();
    let dll = pe_with_marker(2, true, &variant.dll_marker);
    let lib = build_import_library(prefix, exports);
    let map = format!(
        " 0001:00000000 foo 0000000180000000 D:\\a\\_work\\1\\obj\\{}.obj {}\n",
        prefix, variant.map_marker
    )
    .into_bytes();
    write(&dir.join(format!("{prefix}_rt.dll")), &dll);
    write(&dir.join(format!("{prefix}_rt.lib")), &lib);
    write(&dir.join(format!("{prefix}_rt.map")), &map);
    (sha256_bytes(&dll), sha256_bytes(&lib), sha256_bytes(&map))
}

fn build_package(root: &Path, game: GameKind, variant: &Variant) -> WindowsPackageManifest {
    write_runtime_sources(root, game, variant);
    let mut variants = BTreeMap::new();
    for prefix in ["xc2", "xc3", "xc1", "xcx"] {
        let mut entry_variant = variant.clone();
        if prefix != title_prefix(game) {
            entry_variant.dll_marker = format!("dll-{prefix}-static");
            entry_variant.map_marker = format!("map-{prefix}-static");
        }
        variants.insert(prefix, entry_variant);
    }
    let mut titles = BTreeMap::new();
    for prefix in ["xc2", "xc3", "xc1", "xcx"] {
        let exports = launcher_core::setup::native_windows::required_runtime_exports(prefix);
        let (dll_sha, lib_sha, map_sha) = write_runtime_binaries(root, &variants, prefix, &exports);
        titles.insert(
            prefix.to_string(),
            PackageRuntimeTitle {
                dll: format!("share/windows-runtime/{prefix}_rt.dll"),
                import_lib: format!("share/windows-runtime/{prefix}_rt.lib"),
                map: format!("share/windows-runtime/{prefix}_rt.map"),
                dll_sha256: dll_sha,
                import_lib_sha256: lib_sha,
                map_sha256: map_sha,
            },
        );
    }
    let harness = build_harness(root, variant);
    let payload = build_python_payload(root, game, variant.payload_extra);
    let runtime_digest = tree_digest(&root.join("share/runtime-native"));
    let manifest = WindowsPackageManifest {
        schema: 1,
        version: LAUNCHER_PRODUCT_VERSION.into(),
        platform: "windows-x86_64".into(),
        launcher: PackageLauncher {
            path: "xenoblade-launcher.exe".into(),
            sha256: sha256_bytes(variant.launcher_marker.as_bytes()),
        },
        shader_harness: harness,
        runtime_sources: PackageRuntimeSources {
            path: "share/runtime-native".into(),
            digest: runtime_digest,
        },
        windows_runtime: PackageWindowsRuntime {
            abi_version: 3,
            titles,
        },
        notices: PackageNotices {
            license: NoticedPath {
                path: "licenses/LICENSE".into(),
                sha256: "1".repeat(64),
            },
            third_party: NoticedPath {
                path: "licenses/THIRD_PARTY_NOTICES.md".into(),
                sha256: "2".repeat(64),
            },
            shader_harness_licenses: NoticedDigest {
                path: "licenses/shader-harness".into(),
                digest: "3".repeat(64),
            },
            runtime_native: RuntimeNativeNotices {
                license: "licenses/runtime-native/LICENSE".into(),
                third_party: "licenses/runtime-native/THIRD_PARTY_NOTICES.md".into(),
                codec_notices: "licenses/runtime-native/CODECS_NOTE.md".into(),
            },
        },
        python_payload: Some(payload),
        toolchain: Some(PackageToolchain {
            zig: PackageZig {
                version: "0.17.0".into(),
                archive: "share/toolchain/zig-x86_64-windows-0.17.0.zip".into(),
                archive_sha256: "4".repeat(64),
                archive_size: 1,
                license: "licenses/zig-LICENSE".into(),
            },
        }),
    };
    manifest.validate().unwrap();
    write_package_manifest(root, &manifest);
    manifest
}

fn write_package_manifest(root: &Path, manifest: &WindowsPackageManifest) {
    manifest.validate().unwrap();
    write(
        &root.join("manifest.json"),
        serde_json::to_vec_pretty(manifest).unwrap(),
    );
}

fn refresh_package_manifest(root: &Path, manifest: &mut WindowsPackageManifest) {
    manifest.runtime_sources.digest = tree_digest(&root.join("share/runtime-native"));
    write_package_manifest(root, manifest);
}

fn refresh_runtime_title(root: &Path, manifest: &mut WindowsPackageManifest, prefix: &str) {
    let entry = manifest.windows_runtime.titles.get_mut(prefix).unwrap();
    entry.dll_sha256 = sha256_file(&root.join(&entry.dll));
    entry.import_lib_sha256 = sha256_file(&root.join(&entry.import_lib));
    entry.map_sha256 = sha256_file(&root.join(&entry.map));
}

fn update_launcher_only(root: &Path, manifest: &mut WindowsPackageManifest, marker: &str) {
    manifest.launcher.sha256 = sha256_bytes(marker.as_bytes());
    write_package_manifest(root, manifest);
}

fn update_site_package(
    root: &Path,
    manifest: &mut WindowsPackageManifest,
    game: GameKind,
    new_main: &str,
) {
    let sites = root
        .join("share/runtime-native/targets")
        .join(target_dir(game))
        .join("native/sites");
    write(&sites.join("sites-main.txt"), new_main);
    refresh_package_manifest(root, manifest);
}

fn update_header_package(root: &Path, manifest: &mut WindowsPackageManifest, header_text: &str) {
    write(
        &root.join("share/runtime-native/include/nxrt/lifted_header.h"),
        header_text,
    );
    refresh_package_manifest(root, manifest);
}

fn update_dll_package(
    root: &Path,
    manifest: &mut WindowsPackageManifest,
    game: GameKind,
    dll_marker: &str,
    map_marker: &str,
    runtime_marker: &str,
) {
    let prefix = title_prefix(game);
    let exports = launcher_core::setup::native_windows::required_runtime_exports(prefix);
    let dll = pe_with_marker(2, true, dll_marker);
    let lib = build_import_library(prefix, &exports);
    let map = format!(
        " 0001:00000000 foo 0000000180000000 D:\\a\\_work\\1\\obj\\{prefix}.obj {map_marker}\n"
    );
    let dir = root.join("share/windows-runtime");
    write(&dir.join(format!("{prefix}_rt.dll")), &dll);
    write(&dir.join(format!("{prefix}_rt.lib")), &lib);
    write(&dir.join(format!("{prefix}_rt.map")), map.as_bytes());
    refresh_runtime_title(root, manifest, prefix);
    write(
        &root.join("share/runtime-native/src/runtime_marker.txt"),
        runtime_marker,
    );
    refresh_package_manifest(root, manifest);
}

fn update_harness_package(
    root: &Path,
    manifest: &mut WindowsPackageManifest,
    source: &str,
    marker: &str,
) {
    let variant = Variant {
        harness_source: source.into(),
        harness_marker: marker.into(),
        ..Variant::default()
    };
    manifest.shader_harness = build_harness(root, &variant);
    write_package_manifest(root, manifest);
}

fn update_script_package(root: &Path, manifest: &mut WindowsPackageManifest, script: &str) {
    write(
        &root.join("share/runtime-native/vendor/xc2/tools/shader/cache/build_cache.py"),
        script,
    );
    refresh_package_manifest(root, manifest);
}

fn update_payload_package(root: &Path, manifest: &mut WindowsPackageManifest, game: GameKind) {
    manifest.python_payload = Some(build_python_payload(root, game, true));
    write_package_manifest(root, manifest);
}

/// The fake command runner: deterministic compiler objects, link output, lift driver records and
/// shader pipeline outputs. No real process is spawned.
struct UpdateRunner {
    calls: RefCell<Vec<AdapterCommand>>,
    lifted_modules: RefCell<Vec<String>>,
    fail_lift: Cell<bool>,
    fail_link: Cell<bool>,
    fail_translate: Cell<bool>,
}

impl UpdateRunner {
    fn new() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            lifted_modules: RefCell::new(Vec::new()),
            fail_lift: Cell::new(false),
            fail_link: Cell::new(false),
            fail_translate: Cell::new(false),
        }
    }

    fn clear(&self) {
        self.calls.borrow_mut().clear();
        self.lifted_modules.borrow_mut().clear();
    }

    fn compile_sources(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter(|call| {
                call.program
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("zig.exe"))
                    && call.args.iter().any(|arg| arg == "-c")
            })
            .filter_map(|call| arg_after(&call.args, "-c"))
            .map(|source| {
                let path = PathBuf::from(source);
                let module = path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                let file = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                format!("{module}/{file}")
            })
            .collect()
    }

    fn link_calls(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| {
                call.program
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("zig.exe"))
                    && call.args.iter().any(|arg| arg == "c++")
                    && !call.args.iter().any(|arg| arg == "-c")
            })
            .count()
    }

    fn lift_calls(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg.ends_with("windows_lift.py")))
            .count()
    }

    fn translate_calls(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "--ard"))
            .count()
    }

    fn prepare_calls(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "--prepare-shaders"))
            .count()
    }

    fn lift_modules(&self) -> Vec<String> {
        self.lifted_modules.borrow().clone()
    }

    fn emulate_lift(&self, command: &AdapterCommand) -> Result<(), String> {
        let args = &command.args;
        let install = PathBuf::from(arg_after(args, "--install").ok_or("lift: no --install")?);
        let exefs = PathBuf::from(arg_after(args, "--exefs").ok_or("lift: no --exefs")?);
        let sites = PathBuf::from(arg_after(args, "--sites").ok_or("lift: no --sites")?);
        let game_name = arg_after(args, "--game").ok_or("lift: no --game")?;
        let game = game_from_manifest_name(&game_name).ok_or("lift: unknown game")?;
        let app = install.join(WINDOWS_APP_REL);
        let package = app.join("tools/python/Lib/site-packages/nxrecomp");
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else if path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "py")
                {
                    let rel = path
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((rel, sha256_file(&path)));
                }
            }
        }
        let mut py = Vec::new();
        walk(&package, &package, &mut py);
        py.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
        let mut lifter_hasher = Vec::new();
        for (rel, digest) in &py {
            lifter_hasher.extend_from_slice(rel.as_bytes());
            lifter_hasher.push(0);
            lifter_hasher.extend_from_slice(digest.as_bytes());
            lifter_hasher.push(b'\n');
        }
        let lifter = sha256_bytes(&lifter_hasher);
        let records_path = install.join("work/native-windows/state/lift-records.json");
        let previous: serde_json::Value = fs::read(&records_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let previous_modules = previous
            .get("modules")
            .and_then(|value| value.as_object())
            .cloned()
            .unwrap_or_default();
        let same_lifter =
            previous.get("lifter").and_then(|value| value.as_str()) == Some(lifter.as_str());
        let mut modules_record = serde_json::Map::new();
        let mut newly_lifted = Vec::new();
        for module in game.profile().modules {
            let exefs_module = exefs.join(module);
            let mut input_hasher = String::new();
            input_hasher.push_str(&file_fingerprint(&exefs_module));
            input_hasher.push('\n');
            let site_file = sites.join(format!("sites-{module}.txt"));
            if site_file.is_file() {
                input_hasher.push_str(&sha256_file(&site_file));
            }
            let want = sha256_bytes(input_hasher.as_bytes());
            let module_dir = install.join("build/lift").join(module);
            let source = module_dir.join(format!("module_{module}.cpp"));
            let prior_input = previous_modules
                .get(*module)
                .and_then(|value| value.get("input"))
                .and_then(|value| value.as_str());
            let reusable = source.is_file()
                && same_lifter
                && prior_input == Some(want.as_str())
                && !args.iter().any(|arg| arg == "--force");
            if reusable {
                modules_record.insert(
                    module.to_string(),
                    serde_json::json!({"reused": true, "input": want}),
                );
                continue;
            }
            let mut text = format!("// lifted {module} input={want}\n");
            if *module == "main" {
                let header = install
                    .join("app")
                    .join("tools")
                    .join("python")
                    .join("Lib")
                    .join("site-packages")
                    .join("x");
                let _ = header;
                // The package header path is supplied through the lift driver's input tree; the
                // fixture uses the environment override package root when present.
                if let Ok(package_root) = std::env::var("XC2_WINDOWS_PACKAGE_ROOT") {
                    let header = PathBuf::from(package_root)
                        .join("share/runtime-native/include/nxrt/lifted_header.h");
                    if header.is_file() {
                        text.push_str(&format!("// dep: {}\n", header.display()));
                    }
                }
            }
            write(&source, text);
            write(
                &module_dir.join("header.h"),
                format!("#pragma once // {module} header v1\n"),
            );
            modules_record.insert(
                module.to_string(),
                serde_json::json!({"reused": false, "input": want}),
            );
            newly_lifted.push(module.to_string());
        }
        write(
            &records_path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "producer": "launcher/windows_lift.py",
                "bucket": "0x40000",
                "game": title_game_dir(game),
                "lifter": lifter,
                "modules": modules_record,
            }))
            .unwrap(),
        );
        self.lifted_modules.borrow_mut().extend(newly_lifted);
        Ok(())
    }
}

impl CommandRunner for UpdateRunner {
    fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
        self.calls.borrow_mut().push(command.clone());
        let program_name = command
            .program
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if command.args.iter().any(|arg| arg == "--prepare-shaders") {
            let cache = arg_after(&command.args, "--cache")
                .map(PathBuf::from)
                .unwrap_or_else(|| command.cwd.join("shader_cache").join("spirv"));
            let state_path = cache.parent().unwrap_or(&cache).join("prepare.state");
            write(
                &state_path,
                "key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
            );
            return Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        if program_name == "zig.exe" {
            if command.args.first().map(String::as_str) == Some("version") {
                return Ok(CommandOutput {
                    status: 0,
                    stdout: format!("{}\n", "0.17.0"),
                    stderr: String::new(),
                });
            }
            if command.args.iter().any(|arg| arg == "-c") {
                let source =
                    PathBuf::from(arg_after(&command.args, "-c").ok_or("compile has no source")?);
                let temp_object =
                    PathBuf::from(arg_after(&command.args, "-o").ok_or("compile has no object")?);
                let temp_dep =
                    PathBuf::from(arg_after(&command.args, "-MF").ok_or("compile has no dep")?);
                let content = fs::read_to_string(&source).unwrap_or_default();
                let mut deps = vec![source.clone()];
                let header = source
                    .parent()
                    .map(|parent| parent.join("header.h"))
                    .unwrap_or_default();
                if header.is_file() {
                    deps.push(header);
                }
                for line in content.lines() {
                    if let Some(path) = line.trim().strip_prefix("// dep: ") {
                        deps.push(PathBuf::from(path));
                    }
                }
                let dependency_seed: String = deps
                    .iter()
                    .filter_map(|path| fs::read(path).ok())
                    .map(|bytes| sha256_bytes(&bytes))
                    .collect();
                fs::write(
                    &temp_object,
                    coff_object(&format!(
                        "{}:{}:{dependency_seed}",
                        source.display(),
                        content
                    )),
                )
                .map_err(|error| error.to_string())?;
                let escaped = |path: &Path| path.to_string_lossy().replace(' ', "\\ ");
                let mut dep_text = format!(
                    "{}: {}",
                    escaped(&temp_object),
                    escaped(deps.first().unwrap())
                );
                for dep in deps.iter().skip(1) {
                    dep_text.push(' ');
                    dep_text.push_str(&escaped(dep));
                }
                dep_text.push('\n');
                fs::write(&temp_dep, dep_text).map_err(|error| error.to_string())?;
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if self.fail_link.get() {
                return Ok(CommandOutput {
                    status: 1,
                    stdout: String::new(),
                    stderr: "undefined symbol: injected_link_failure".into(),
                });
            }
            let output = PathBuf::from(arg_after(&command.args, "-o").ok_or("link has no output")?);
            let mut hasher = String::new();
            for arg in &command.args {
                hasher.push_str(arg);
                hasher.push('\0');
                if let Some(response) = arg.strip_prefix('@') {
                    if let Ok(text) = fs::read_to_string(response) {
                        hasher.push_str(&text);
                        for line in text.lines() {
                            let object = line.trim().trim_matches('"');
                            if let Ok(bytes) = fs::read(object) {
                                hasher.push_str(&sha256_bytes(&bytes));
                            }
                        }
                    }
                }
            }
            let mut exe = minimal_pe(3, true, false);
            exe.extend_from_slice(&sha256_bytes(hasher.as_bytes()).as_bytes()[..32]);
            write(&output, exe);
            return Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        if program_name == "python.exe" {
            let args = &command.args;
            if args.first().map(String::as_str) == Some("-c") {
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg.ends_with("windows_lift.py")) {
                self.emulate_lift(command)
                    .map_err(|error| format!("fake lift failed: {error}"))?;
                if self.fail_lift.get() {
                    return Ok(CommandOutput {
                        status: 1,
                        stdout: "LIFT_OK\n".into(),
                        stderr: "injected lift failure after partial output".into(),
                    });
                }
                return Ok(CommandOutput {
                    status: 0,
                    stdout: "LIFT_OK\n".into(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg == "--prepare-shaders") {
                let cache = arg_after(args, "--cache")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| command.cwd.join("shader_cache").join("spirv"));
                let state_path = cache.parent().unwrap_or(&cache).join("prepare.state");
                write(
                    &state_path,
                    "key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
                );
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg == "--programs-only") {
                if let Some(programs) = arg_after(args, "--programs") {
                    write(&PathBuf::from(programs), b"programs-v1");
                }
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg == "--ard") {
                if self.fail_translate.get() {
                    return Ok(CommandOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "injected translation failure".into(),
                    });
                }
                let cache =
                    PathBuf::from(arg_after(args, "--cache").ok_or("translate has no cache")?);
                fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
                let harness_hash = arg_after(args, "--harness")
                    .map(|path| sha256_file(&PathBuf::from(path)))
                    .unwrap_or_default();
                let script_hash = args
                    .get(1)
                    .map(|path| sha256_file(&PathBuf::from(path)))
                    .unwrap_or_default();
                write(
                    &cache.join("archive.spv"),
                    format!("spv-translated:{harness_hash}:{script_hash}"),
                );
                write(&cache.join("results.tsv"), b"hash\tresources\narchive\t\n");
                if let Some(work) = arg_after(args, "--work") {
                    write(
                        &PathBuf::from(work).join("files.tsv"),
                        b"archive.vert\tarchive.frag\n",
                    );
                }
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if args.iter().any(|arg| arg == "--blocks") {
                return Ok(CommandOutput {
                    status: 0,
                    stdout:
                        "{\"translated\":0,\"installed\":0,\"rejected\":0,\"event\":\"done\"}\n"
                            .into(),
                    stderr: String::new(),
                });
            }
            return Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        Ok(CommandOutput {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

struct Fixture {
    root: PathBuf,
    package_root: PathBuf,
    install: PathBuf,
    game: GameKind,
    manifest: WindowsPackageManifest,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn make_fixture(tag: &str, game: GameKind) -> Fixture {
    let root = temp_dir(tag);
    let package_root = root.join("package");
    let install = root.join("install");
    fs::create_dir_all(&package_root).unwrap();
    fs::create_dir_all(&install).unwrap();
    let variant = Variant::default();
    let manifest = build_package(&package_root, game, &variant);
    // A fake pinned Zig tool exists in the install work tree; doctor verifies it as PE32+ x64
    // and asks the runner for its version.
    let zig_dir = install.join("work/native-windows/tools/zig-0.17.0");
    write(&zig_dir.join("zig.exe"), pe_with_marker(3, false, "zig"));
    fs::create_dir_all(zig_dir.join("lib")).unwrap();

    // Ingest view: valid NSO modules and the title archive/romfs content.
    let profile = game.profile();
    for module in profile.modules {
        let build_id = profile
            .module_build_id(module)
            .unwrap_or_else(|| profile.main_build_id());
        write(
            &install.join("exefs").join(module),
            nso_module(build_id, module),
        );
    }
    match game {
        GameKind::Xc1 => write(&install.join("romfs/program0.bin"), b"xb1"),
        GameKind::Xcx => write(&install.join("romfs/sts.ard"), b"xbx-archive"),
        _ => write(
            &install
                .join("romfs")
                .join(profile.romfs_archive.unwrap_or("archive.ard")),
            b"archive",
        ),
    }
    Fixture {
        root,
        package_root,
        install,
        game,
        manifest,
    }
}

fn write_install_status(install: &Path) {
    for step in ["doctor", "ingest", "lift", "link", "shaders", "done"] {
        run_manifest_update(install, step, "done", "fixture Setup step complete").unwrap();
    }
}

fn simulate_play_growth(fixture: &Fixture) {
    let cache = fixture.install.join("shader_cache/spirv");
    write(&cache.join("grown.spv"), b"spv-grown");
    let results = cache.join("results.tsv");
    let mut text = fs::read_to_string(&results).unwrap_or_default();
    text.push_str("grown\t.\tfragment\n");
    write(&results, text);
    write(
        &fixture.install.join("pipeline_keys.bin"),
        b"NXPKEYS2\x00\x00\x00\x00\x00\x00\x00\x00grown",
    );
    let programs = fixture.install.join("shader_cache/programs.bin");
    let mut bytes = fs::read(&programs).unwrap_or_default();
    bytes.extend_from_slice(b"-grown");
    write(&programs, bytes);
    write(
        &fixture.install.join("shader_cache/prepare.state"),
        "key: scheme=3 programs=2 rasters=2 keys=0123456789abcdef keyrecords=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 2\nprepared: 2\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
    );
}

fn prepare_initial_install(fixture: &Fixture, runner: &UpdateRunner) {
    std::env::set_var("XC2_WINDOWS_PACKAGE_ROOT", &fixture.package_root);
    let cancel = CancelToken::new();
    let mut log = Vec::new();
    let engine = NativeWindowsSetup {
        runner,
        paths: WindowsSetupPaths::new(&fixture.install, &fixture.package_root),
        package: fixture.manifest.clone(),
        game: fixture.game,
        jobs: 2,
        jobs_reason: String::new(),
    };
    engine.doctor(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "initial doctor failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    // XB1 has no archive translation in the Windows shader pipeline; model the installed static
    // carrier cache and recorded pipeline keys a real XB1 Setup/Play leaves behind.
    if fixture.game == GameKind::Xc1 {
        let cache = fixture.install.join("shader_cache/spirv");
        write(&cache.join("archive.spv"), b"spv-translated");
        write(&cache.join("results.tsv"), b"hash\tresources\narchive\t\n");
        write(
            &fixture.install.join("pipeline_keys.bin"),
            b"NXPKEYS2\x00\x00\x00\x00\x00\x00\x00\x00fixture-record",
        );
    }
    engine.lift(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "initial lift failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    engine.link(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "initial link failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    engine.shaders(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "initial shaders failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    engine.done(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "initial done failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    write_install_status(&fixture.install);
    runner.clear();
}

fn re_setup(fixture: &Fixture, runner: &UpdateRunner) -> launcher_core::setup::SetupRunReport {
    std::env::set_var("XC2_WINDOWS_PACKAGE_ROOT", &fixture.package_root);
    let runner_inner = runner;
    let request = SetupRequest {
        python: PathBuf::new(),
        payload_root: fixture.install.join(WINDOWS_APP_REL),
        install_root: fixture.install.clone(),
        input: GameInput::Dump(fixture.install.clone()),
        jobs: 2,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let options = SetupRunOptions {
        mode: SetupMode::Package,
        game: fixture.game,
        build_target: launcher_core::runtime::BuildTarget::WindowsNative,
        translation: false,
        resume: true,
        jobs: 2,
        install_root_explicit: true,
        run_upstream_doctor: true,
        data_dir: Some(fixture.root.join("data")),
        cache_dir: Some(fixture.root.join("cache")),
        managed_venv: false,
        ..SetupRunOptions::default()
    };
    // The orchestrator holds one runner reference; wrap the shared fixture runner through an
    // adapter that forwards to the same call log and state.
    struct Forward<'a>(&'a UpdateRunner);
    impl CommandRunner for Forward<'_> {
        fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
            self.0.run(command)
        }
    }
    let forward = Forward(runner_inner);
    let orchestrator = SetupOrchestrator {
        runner: &forward,
        native: NativeLinuxSetup {
            zig: None,
            host_is_linux: true,
            search_path: false,
        },
        translation: None,
        observer: None,
        bootstrap_http: None,
    };
    orchestrator.run(&request, &options, &CancelToken::new())
}

fn play_ready(fixture: &Fixture) -> Result<(), String> {
    std::env::set_var("XC2_WINDOWS_PACKAGE_ROOT", &fixture.package_root);
    let layout = NativeWindowsLayout::for_game(fixture.game, &fixture.install);
    let capability = NativeWindowsBackend::new().capability(&layout.launch_target());
    if !capability.available {
        return Err(capability
            .reason
            .unwrap_or_else(|| "native Windows backend unavailable".into()));
    }
    NativeWindowsBackend::new()
        .plan(&layout.launch_target(), &LaunchRequest::default())
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn step_state(report: &launcher_core::setup::SetupRunReport, id: &str) -> StepRunState {
    report
        .step(id)
        .unwrap_or_else(|| panic!("missing step {id}"))
        .state
}

fn tree_snapshot(root: &Path, dirs: &[&str]) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    for dir in dirs {
        let path = root.join(dir);
        if path.is_dir() {
            let mut local = BTreeMap::new();
            walk(&path, &path, &mut local);
            for (rel, bytes) in local {
                out.insert(format!("{dir}/{rel}"), bytes);
            }
        }
    }
    out
}

fn install_artifacts(fixture: &Fixture) -> BTreeMap<String, Vec<u8>> {
    let mut out = tree_snapshot(
        &fixture.install,
        &[
            "build/lift",
            "work/native-windows/obj",
            "shader_cache",
            "app/xc2/sites",
            "app/tools/pbr",
            "app/tools/shader",
            "app/tools/python/Lib/site-packages/games",
        ],
    );
    for name in [
        format!("{}.exe", fixture.game.profile().executable),
        format!("{}_rt.dll", title_prefix(fixture.game)),
        format!("runtime/{}_rt.lib", title_prefix(fixture.game)),
        format!("runtime/{}_rt.map", title_prefix(fixture.game)),
        NATIVE_WINDOWS_MANIFEST_REL.to_string(),
    ] {
        if let Ok(bytes) = fs::read(fixture.install.join(&name)) {
            out.insert(name, bytes);
        }
    }
    out
}

fn native_manifest(fixture: &Fixture) -> WindowsInstallManifest {
    read_windows_install_manifest(&fixture.install).unwrap()
}

#[test]
fn windows_package_update_invalidation_matrix() {
    // -----------------------------------------------------------------------------------------
    // Unchanged package + launcher-only change: no lift, compile, relink or reshader work.
    // -----------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let fixture = make_fixture(&format!("unchanged-{}", game.profile().label), game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        assert!(play_ready(&fixture).is_ok(), "{game}: baseline Play ready");
        assert!(package_stale_detail(&fixture.install, game).is_none());
        if game == GameKind::Xc2 {
            // Normal gameplay growth appends translations, pipeline keys and program records.
            // It must remain playable and must not force the shaders step to rerun.
            simulate_play_growth(&fixture);
            assert!(
                play_ready(&fixture).is_ok(),
                "gameplay cache growth must keep Play available"
            );
        }
        let before = install_artifacts(&fixture);
        let manifest_before = native_manifest(&fixture);

        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: unchanged Re-Setup completed: {:?}",
            report.error
        );
        for id in ["ingest", "lift", "link", "shaders", "done"] {
            assert_eq!(
                step_state(&report, id),
                StepRunState::Skipped,
                "{game}: unchanged {id} must be reused"
            );
        }
        assert_eq!(runner.compile_sources(), Vec::<String>::new(), "{game}");
        assert_eq!(runner.link_calls(), 0, "{game}: unchanged must not relink");
        assert_eq!(runner.lift_calls(), 0, "{game}: unchanged must not relift");
        assert_eq!(
            runner.translate_calls(),
            0,
            "{game}: unchanged must not retranslate"
        );
        assert_eq!(
            runner.prepare_calls(),
            0,
            "{game}: unchanged must not reprepare"
        );
        assert_eq!(
            install_artifacts(&fixture),
            before,
            "{game}: unchanged artifacts byte-identical"
        );
        assert_eq!(native_manifest(&fixture).link, manifest_before.link);
        assert!(play_ready(&fixture).is_ok(), "{game}: unchanged Play ready");

        // Launcher-only package change: package identity excludes the launcher hash, so every
        // compatible artifact stays ready and Re-Setup does no artifact work.
        runner.clear();
        let mut manifest = fixture.manifest.clone();
        update_launcher_only(&fixture.package_root, &mut manifest, "launcher-v2");
        assert!(
            package_stale_detail(&fixture.install, game).is_none(),
            "{game}: launcher-only change keeps package identity current"
        );
        assert!(
            play_ready(&fixture).is_ok(),
            "{game}: launcher-only Play remains ready"
        );
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: launcher-only Re-Setup completed: {:?}",
            report.error
        );
        for id in ["ingest", "lift", "link", "shaders", "done"] {
            assert_eq!(
                step_state(&report, id),
                StepRunState::Skipped,
                "{game}: {id}"
            );
        }
        assert_eq!(runner.compile_sources(), Vec::<String>::new(), "{game}");
        assert_eq!(runner.link_calls(), 0, "{game}");
        assert_eq!(runner.lift_calls(), 0, "{game}");
        assert_eq!(runner.translate_calls(), 0, "{game}");
        assert_eq!(runner.prepare_calls(), 0, "{game}");
        assert_eq!(
            install_artifacts(&fixture),
            before,
            "{game}: launcher-only artifacts untouched"
        );
    }

    // -----------------------------------------------------------------------------------------
    // Overlay site-list change: only main relifts, recompiles and relinks; DLL unchanged; shader
    // cache reused; only pipeline preparation is invalidated.
    // -----------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let fixture = make_fixture(&format!("site-{}", game.profile().label), game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let before = install_artifacts(&fixture);
        let manifest_before = native_manifest(&fixture);
        let shader_before = tree_snapshot(&fixture.install, &["shader_cache/spirv"]);
        let unrelated_site = fixture
            .package_root
            .join("share/runtime-native/targets")
            .join(target_dir(game))
            .join("native/sites/sites-sdk.txt");
        let unrelated_before = fs::read(&unrelated_site).unwrap();

        let stale_site = fixture.install.join("app/xc2/sites/sites-stale.txt");
        write(&stale_site, "stale\n");
        let mut manifest = fixture.manifest.clone();
        update_site_package(
            &fixture.package_root,
            &mut manifest,
            game,
            "0x1000 main-hook v2\n0x9000 inline v2\n",
        );
        assert_eq!(fs::read(&unrelated_site).unwrap(), unrelated_before);
        let stale = package_stale_detail(&fixture.install, game).expect("site change is stale");
        assert!(stale.contains("site lists"), "{game}: {stale}");
        assert!(
            play_ready(&fixture).is_err(),
            "{game}: old artifacts are not current for new package"
        );

        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: site Re-Setup completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "ingest"), StepRunState::Skipped);
        assert_eq!(step_state(&report, "lift"), StepRunState::Done);
        assert_eq!(step_state(&report, "link"), StepRunState::Done);
        assert_eq!(step_state(&report, "shaders"), StepRunState::Done);
        assert_eq!(step_state(&report, "done"), StepRunState::Done);
        assert_eq!(runner.lift_calls(), 1, "{game}: lift driver ran");
        assert_eq!(
            runner.lift_modules(),
            vec!["main".to_string()],
            "{game}: only main relifted"
        );
        assert_eq!(
            runner.compile_sources(),
            vec!["main/module_main.cpp".to_string()],
            "{game}: only the affected lifted object recompiled"
        );
        assert_eq!(runner.link_calls(), 1, "{game}: executable relinked");
        assert_eq!(
            runner.translate_calls(),
            0,
            "{game}: translator cache reused"
        );
        assert_eq!(
            runner.prepare_calls(),
            1,
            "{game}: pipeline preparation refreshed"
        );
        assert!(
            !stale_site.exists(),
            "{game}: stale installed site file was removed during package sync"
        );
        let after = install_artifacts(&fixture);
        assert_eq!(
            fs::read(
                fixture
                    .install
                    .join(format!("{}_rt.dll", title_prefix(game)))
            )
            .unwrap(),
            before
                .get(&format!("{}_rt.dll", title_prefix(game)))
                .unwrap()
                .clone()
                .to_vec(),
            "{game}: runtime DLL bytes unchanged"
        );
        assert_eq!(
            tree_snapshot(&fixture.install, &["shader_cache/spirv"]),
            shader_before,
            "{game}: translated shader cache unchanged"
        );
        for module in game.profile().modules {
            let key = format!("build/lift/{module}/module_{module}.cpp");
            if *module == "main" {
                assert_ne!(
                    after.get(&key),
                    before.get(&key),
                    "{game}: main lifted source changed"
                );
            } else {
                assert_eq!(
                    after.get(&key),
                    before.get(&key),
                    "{game}: {module} lifted source unchanged"
                );
            }
        }
        assert_ne!(
            fs::read(
                fixture
                    .install
                    .join(format!("{}.exe", game.profile().executable))
            )
            .unwrap(),
            *before
                .get(&format!("{}.exe", game.profile().executable))
                .unwrap(),
            "{game}: relink rewrote the boot executable"
        );
        let manifest_after = native_manifest(&fixture);
        assert_ne!(manifest_after.link, manifest_before.link);
        let shared_after: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.install.join("build/install-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            shared_after["lift"]["modules"]["main"],
            serde_json::json!(manifest_after.lift.modules["main"])
        );
        assert_ne!(
            manifest_after.executable_link, manifest_before.executable_link,
            "{game}: relinked executable records its new input identity"
        );
        assert!(
            play_ready(&fixture).is_ok(),
            "{game}: Play ready after site update"
        );
        assert!(lift_complete(&fixture.install, game));
        assert!(link_current(&fixture.install, game));
        assert!(shaders_complete(&fixture.install, game));
    }

    // -----------------------------------------------------------------------------------------
    // Runtime header used by one lifted module: only that object recompiles and relinks.
    // -----------------------------------------------------------------------------------------
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("header-xb2", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let before = install_artifacts(&fixture);
        let dll_before = fs::read(fixture.install.join("xc2_rt.dll")).unwrap();
        let mut manifest = fixture.manifest.clone();
        update_header_package(
            &fixture.package_root,
            &mut manifest,
            "#pragma once\n#define LIFTED_HEADER_VALUES 2\n",
        );
        assert!(package_stale_detail(&fixture.install, game)
            .expect("runtime header change is stale")
            .contains("runtime source closure"));
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "header Re-Setup completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "lift"), StepRunState::Skipped);
        assert_eq!(step_state(&report, "link"), StepRunState::Done);
        assert_eq!(runner.lift_calls(), 0, "a runtime header does not relift");
        assert_eq!(
            runner.compile_sources(),
            vec!["main/module_main.cpp".to_string()],
            "dependency markers recompile only the affected module object"
        );
        assert_eq!(
            runner.link_calls(),
            1,
            "changed object relinks the executable"
        );
        assert_eq!(
            runner.translate_calls(),
            0,
            "shader translation cache stays"
        );
        assert_eq!(
            runner.prepare_calls(),
            1,
            "relinked executable refreshes preparation only"
        );
        assert_eq!(
            fs::read(fixture.install.join("xc2_rt.dll")).unwrap(),
            dll_before
        );
        let after = install_artifacts(&fixture);
        assert_eq!(
            after.get("build/lift/sdk/module_sdk.cpp"),
            before.get("build/lift/sdk/module_sdk.cpp")
        );
        assert_ne!(
            after.get("work/native-windows/obj/main/module_main.o"),
            before.get("work/native-windows/obj/main/module_main.o")
        );
        assert_eq!(
            after.get("work/native-windows/obj/sdk/module_sdk.o"),
            before.get("work/native-windows/obj/sdk/module_sdk.o")
        );
        assert!(play_ready(&fixture).is_ok());
    }

    // -----------------------------------------------------------------------------------------
    // Runtime DLL-only change: refresh DLL/map/manifests with no compile and no executable
    // relink; Play verifies the new DLL identity and rejects the old one.
    // -----------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let fixture = make_fixture(&format!("dll-{}", game.profile().label), game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let prefix = title_prefix(game);
        let before = install_artifacts(&fixture);
        let exe_before = fs::read(
            fixture
                .install
                .join(format!("{}.exe", game.profile().executable)),
        )
        .unwrap();
        let old_dll = fs::read(fixture.install.join(format!("{prefix}_rt.dll"))).unwrap();
        let manifest_before = native_manifest(&fixture);

        let mut manifest = fixture.manifest.clone();
        update_dll_package(
            &fixture.package_root,
            &mut manifest,
            game,
            "dll-v2",
            "map-v2",
            "boot-source-v2",
        );
        let new_dll = fs::read(
            fixture
                .package_root
                .join(format!("share/windows-runtime/{prefix}_rt.dll")),
        )
        .unwrap();
        assert_ne!(new_dll, old_dll);
        assert!(
            package_stale_detail(&fixture.install, game)
                .expect("DLL-only update is stale")
                .contains("runtime DLL"),
            "{game}"
        );
        assert!(
            play_ready(&fixture).is_err(),
            "{game}: old installed DLL is not accepted as current"
        );

        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: DLL-only Re-Setup completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "ingest"), StepRunState::Skipped);
        assert_eq!(step_state(&report, "lift"), StepRunState::Skipped);
        assert_eq!(step_state(&report, "link"), StepRunState::Done);
        assert_eq!(step_state(&report, "shaders"), StepRunState::Done);
        assert_eq!(step_state(&report, "done"), StepRunState::Done);
        assert_eq!(
            runner.compile_sources(),
            Vec::<String>::new(),
            "{game}: no compile"
        );
        assert_eq!(runner.link_calls(), 0, "{game}: no Zig link");
        assert_eq!(runner.lift_calls(), 0, "{game}: no lift");
        assert_eq!(runner.translate_calls(), 0, "{game}: no retranslation");
        assert_eq!(
            runner.prepare_calls(),
            1,
            "{game}: runtime-only change refreshes preparation"
        );
        assert_eq!(
            fs::read(
                fixture
                    .install
                    .join(format!("{}.exe", game.profile().executable))
            )
            .unwrap(),
            exe_before,
            "{game}: executable bytes preserved"
        );
        assert_eq!(
            fs::read(fixture.install.join(format!("{prefix}_rt.dll"))).unwrap(),
            new_dll,
            "{game}: new runtime DLL published"
        );
        let manifest_after = native_manifest(&fixture);
        assert_eq!(
            manifest_after.artifact.sha256, manifest_before.artifact.sha256,
            "{game}: artifact identity preserved"
        );
        assert_eq!(
            manifest_after.artifact.size, manifest_before.artifact.size,
            "{game}: artifact size preserved"
        );
        assert_eq!(
            manifest_after.executable_link, manifest_before.executable_link,
            "{game}"
        );
        assert_ne!(
            manifest_after.link, manifest_before.link,
            "{game}: manifest link updates"
        );
        assert_eq!(manifest_after.runtime.dll.sha256, sha256_bytes(&new_dll));
        assert_ne!(
            manifest_after.runtime.dll.sha256,
            manifest_before.runtime.dll.sha256
        );
        assert_eq!(
            manifest_after.package.as_ref().unwrap().runtime_dll_sha256,
            sha256_bytes(&new_dll)
        );
        let shared: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.install.join("build/install-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(shared["link"], serde_json::json!(manifest_after.link));
        assert_eq!(
            shared["executable_link"],
            serde_json::json!(manifest_after.executable_link.clone().unwrap())
        );
        let after = install_artifacts(&fixture);
        for name in [
            "build/lift/main/module_main.cpp",
            "work/native-windows/obj/main/module_main.o",
            "shader_cache/spirv/archive.spv",
            "shader_cache/spirv/results.tsv",
        ] {
            if let Some(before_bytes) = before.get(name) {
                assert_eq!(
                    after.get(name),
                    Some(before_bytes),
                    "{game}: {name} preserved"
                );
            }
        }
        assert!(
            play_ready(&fixture).is_ok(),
            "{game}: Play verifies new DLL identity"
        );
        let verified = read_windows_install_manifest(&fixture.install).unwrap();
        verified.verify_on_disk(&fixture.install).unwrap();
    }

    // -----------------------------------------------------------------------------------------
    // Shader translator and translation-script changes: gate is not skipped; cache invalidates
    // only when translator inputs changed; ordinary runtime changes keep the cache.
    // -----------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xcx] {
        let fixture = make_fixture(&format!("translator-{}", game.profile().label), game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let cache_before = tree_snapshot(&fixture.install, &["shader_cache"]);
        assert!(
            cache_before.keys().any(|key| key.ends_with("archive.spv")),
            "{game}: baseline translated cache exists"
        );
        let mut manifest = fixture.manifest.clone();
        update_harness_package(
            &fixture.package_root,
            &mut manifest,
            "harness-source-v2",
            "harness-v2",
        );
        let detail = package_translator_identity(&fixture.package_root, &manifest).0;
        assert!(detail.contains("harness-v2") || !detail.is_empty());
        assert!(
            !shader_readiness(&fixture.install, game).playable(),
            "{game}: changed package harness blocks Play until Setup"
        );
        assert!(!shaders_complete(&fixture.install, game));
        assert!(play_ready(&fixture).is_err());

        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: translator Re-Setup completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "lift"), StepRunState::Skipped, "{game}");
        assert_eq!(step_state(&report, "link"), StepRunState::Done, "{game}");
        assert_eq!(step_state(&report, "shaders"), StepRunState::Done, "{game}");
        assert_eq!(step_state(&report, "done"), StepRunState::Done, "{game}");
        assert_eq!(runner.compile_sources(), Vec::<String>::new(), "{game}");
        assert_eq!(
            runner.link_calls(),
            0,
            "{game}: harness change does not relink"
        );
        assert_eq!(
            runner.translate_calls(),
            1,
            "{game}: translator change retranslates"
        );
        assert_eq!(runner.prepare_calls(), 1, "{game}");
        let cache_after = tree_snapshot(&fixture.install, &["shader_cache"]);
        assert_ne!(
            cache_after, cache_before,
            "{game}: translated cache invalidated"
        );
        let stamp: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.install.join("build/shader-cache-stamp.json")).unwrap(),
        )
        .unwrap();
        assert!(
            stamp["harness"]
                .as_str()
                .unwrap()
                .contains(&sha256_bytes(b"harness-source-v2")),
            "{game}: {stamp}"
        );
        assert!(
            play_ready(&fixture).is_ok(),
            "{game}: Play ready after retranslation"
        );
        assert!(shaders_complete(&fixture.install, game));
    }
    // Script change (required shader input) invalidates the cache too.
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("script-xb2", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let mut manifest = fixture.manifest.clone();
        update_script_package(
            &fixture.package_root,
            &mut manifest,
            "# build_cache v2 changed translator input\n",
        );
        assert!(!shaders_complete(&fixture.install, game));
        assert!(!shader_readiness(&fixture.install, game).playable());
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "script Re-Setup completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "shaders"), StepRunState::Done);
        assert_eq!(
            runner.translate_calls(),
            1,
            "script change invalidates translation"
        );
        assert_eq!(runner.link_calls(), 0, "script-only change does not relink");
        assert!(shaders_complete(&fixture.install, game));
        assert!(play_ready(&fixture).is_ok());
    }

    // -----------------------------------------------------------------------------------------
    // Payload change: doctor replaces app, restages sites/tools/config, lift runs and restages.
    // -----------------------------------------------------------------------------------------
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("payload-xb2", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let mut manifest = fixture.manifest.clone();
        update_payload_package(&fixture.package_root, &mut manifest, game);
        assert!(package_stale_detail(&fixture.install, game)
            .expect("payload update is stale")
            .contains("managed Python payload"));
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "payload Re-Setup completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "lift"), StepRunState::Done);
        assert_eq!(step_state(&report, "link"), StepRunState::Done);
        assert_eq!(runner.lift_calls(), 1);
        assert!(
            !runner.lift_modules().is_empty(),
            "new lifter fingerprints re-lift modules"
        );
        assert!(fixture
            .install
            .join("app/xc2/sites/sites-main.txt")
            .is_file());
        assert!(fixture
            .install
            .join("app/tools/shader/cache/build_cache.py")
            .is_file());
        assert!(fixture
            .install
            .join("app/tools/pbr/workbench_server.py")
            .is_file());
        assert!(fixture
            .install
            .join("app/tools/python/Lib/site-packages/nxrecomp/extra.py")
            .is_file());
        assert!(fixture
            .install
            .join("app/tools/python/Lib/site-packages/games/xc2ns2/config.py")
            .is_file());
        assert!(play_ready(&fixture).is_ok());
    }

    // -----------------------------------------------------------------------------------------
    // Full package replacement (fresh package directory tree) works like an overlay update.
    // -----------------------------------------------------------------------------------------
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("full-replace", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let variant = Variant {
            site_main: "0x1000 main-hook full-v2\n".into(),
            dll_marker: "dll-full-v2".into(),
            map_marker: "map-full-v2".into(),
            runtime_marker: "boot-source-full-v2".into(),
            ..Default::default()
        };
        fs::remove_dir_all(&fixture.package_root).unwrap();
        fs::create_dir_all(&fixture.package_root).unwrap();
        let replacement = build_package(&fixture.package_root, game, &variant);
        // Same package identity fields changed; old installation must be stale.
        assert!(package_stale_detail(&fixture.install, game).is_some());
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "full replacement completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "lift"), StepRunState::Done);
        assert_eq!(runner.lift_modules(), vec!["main".to_string()]);
        assert_eq!(
            runner.compile_sources(),
            vec!["main/module_main.cpp".to_string()]
        );
        assert_eq!(runner.link_calls(), 1);
        assert!(play_ready(&fixture).is_ok());
        let manifest_after = native_manifest(&fixture);
        assert_eq!(
            manifest_after.package.as_ref().unwrap().runtime_dll_sha256,
            replacement.windows_runtime.titles["xc2"].dll_sha256
        );
    }

    // -----------------------------------------------------------------------------------------
    // Failed/interrupted update: publication rollback and readiness rejection; next Setup resumes.
    // -----------------------------------------------------------------------------------------
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("failed-link", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let generation_before = {
            let mut out = BTreeMap::new();
            for name in [
                "xc2_boot.exe",
                "xc2_rt.dll",
                "runtime/xc2_rt.lib",
                "runtime/xc2_rt.map",
                "build/native-windows/install-manifest.json",
            ] {
                out.insert(
                    name.to_string(),
                    fs::read(fixture.install.join(name)).unwrap(),
                );
            }
            out
        };
        let mut manifest = fixture.manifest.clone();
        update_site_package(
            &fixture.package_root,
            &mut manifest,
            game,
            "0x1000 main-hook failed-v2\n",
        );
        runner.clear();
        runner.fail_link.set(true);
        let report = re_setup(&fixture, &runner);
        assert_eq!(report.state, SetupRunState::Failed);
        assert_eq!(step_state(&report, "link"), StepRunState::Failed);
        let generation_after = {
            let mut out = BTreeMap::new();
            for name in [
                "xc2_boot.exe",
                "xc2_rt.dll",
                "runtime/xc2_rt.lib",
                "runtime/xc2_rt.map",
                "build/native-windows/install-manifest.json",
            ] {
                out.insert(
                    name.to_string(),
                    fs::read(fixture.install.join(name)).unwrap(),
                );
            }
            out
        };
        assert_eq!(
            generation_after, generation_before,
            "failed link rolled back the generation"
        );
        assert!(
            play_ready(&fixture).is_err(),
            "stale installed artifacts must not be ready"
        );
        assert!(!link_current(&fixture.install, game));
        assert!(!lift_complete(&fixture.install, game));
        runner.fail_link.set(false);
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "resumed Setup completed: {:?}",
            report.error
        );
        assert!(play_ready(&fixture).is_ok());
    }
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("failed-lift", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let exe_before = fs::read(fixture.install.join("xc2_boot.exe")).unwrap();
        let dll_before = fs::read(fixture.install.join("xc2_rt.dll")).unwrap();
        let mut manifest = fixture.manifest.clone();
        update_site_package(
            &fixture.package_root,
            &mut manifest,
            game,
            "0x1000 main-hook incomplete-lift\n",
        );
        runner.clear();
        runner.fail_lift.set(true);
        let report = re_setup(&fixture, &runner);
        assert_eq!(report.state, SetupRunState::Failed);
        assert_eq!(step_state(&report, "lift"), StepRunState::Failed);
        assert_eq!(
            fs::read(fixture.install.join("xc2_boot.exe")).unwrap(),
            exe_before
        );
        assert_eq!(
            fs::read(fixture.install.join("xc2_rt.dll")).unwrap(),
            dll_before
        );
        assert!(!lift_complete(&fixture.install, game));
        assert!(!link_current(&fixture.install, game));
        assert!(play_ready(&fixture).is_err());
        runner.fail_lift.set(false);
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "resumed lift Setup completed: {:?}",
            report.error
        );
        assert!(lift_complete(&fixture.install, game));
        assert!(play_ready(&fixture).is_ok());
    }
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("failed-shader", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let mut manifest = fixture.manifest.clone();
        update_harness_package(
            &fixture.package_root,
            &mut manifest,
            "harness-source-fail",
            "harness-fail",
        );
        runner.clear();
        runner.fail_translate.set(true);
        let report = re_setup(&fixture, &runner);
        assert_eq!(report.state, SetupRunState::Failed);
        assert_eq!(step_state(&report, "shaders"), StepRunState::Failed);
        assert!(
            !shader_readiness(&fixture.install, game).playable(),
            "incomplete shader translation is not playable"
        );
        assert!(!shaders_complete(&fixture.install, game));
        assert!(
            play_ready(&fixture).is_err(),
            "Play rejects the incomplete shader update"
        );
        runner.fail_translate.set(false);
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "resumed shader Setup completed: {:?}",
            report.error
        );
        assert!(shaders_complete(&fixture.install, game));
        assert!(play_ready(&fixture).is_ok());
    }

    // -----------------------------------------------------------------------------------------
    // Old installation without the package identity record is stale once with a package present.
    // -----------------------------------------------------------------------------------------
    {
        let game = GameKind::Xc2;
        let fixture = make_fixture("legacy-record", game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let mut manifest = native_manifest(&fixture);
        manifest.package = None;
        manifest.executable_link = None;
        write(
            &fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        );
        let detail = package_stale_detail(&fixture.install, game)
            .expect("old manifest without package identity is stale");
        assert!(detail.contains("predates the package identity"), "{detail}");
        assert!(!link_current(&fixture.install, game));
        assert!(play_ready(&fixture).is_err());
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "legacy record refresh completed: {:?}",
            report.error
        );
        assert!(native_manifest(&fixture).package.is_some());
        assert!(play_ready(&fixture).is_ok());
    }

    // -----------------------------------------------------------------------------------------
    // Manifest recovery: missing/corrupt/partial records with valid artifacts are rebuilt from
    // the transactional link record without compiling or relinking; tampered artifacts refuse.
    // -----------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let fixture = make_fixture(&format!("repair-{}", game.profile().label), game);
        let runner = UpdateRunner::new();
        prepare_initial_install(&fixture, &runner);
        let native_path = fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL);
        let shared_path = fixture.install.join("build/install-manifest.json");
        let sidecar_path = fixture.install.join(WINDOWS_LINK_RECORD_REL);
        let original_native = fs::read(&native_path).unwrap();
        assert!(sidecar_path.is_file(), "{game}: link record written");
        let shared_value: serde_json::Value =
            serde_json::from_slice(&fs::read(&shared_path).unwrap()).unwrap();
        assert!(
            shared_value.get("windows_native_manifest").is_some(),
            "{game}: shared manifest embeds the native record"
        );

        // Shared manifest partial: keep the lift only, drop the completion keys.
        let partial = serde_json::json!({
            "version": 1,
            "lift": shared_value["lift"].clone(),
        });
        write(&shared_path, serde_json::to_vec(&partial).unwrap());
        assert!(
            !link_current(&fixture.install, game),
            "{game}: partial shared manifest is stale"
        );
        assert!(
            !launcher_core::platform::native_windows::native_ready(&fixture.install, game),
            "{game}: partial shared manifest is not ready"
        );
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: partial shared repair completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "link"), StepRunState::Done, "{game}");
        assert_eq!(runner.compile_sources(), Vec::<String>::new(), "{game}");
        assert_eq!(runner.link_calls(), 0, "{game}: repair must not relink");
        assert_eq!(runner.lift_calls(), 0, "{game}: repair must not relift");
        assert_eq!(fs::read(&native_path).unwrap(), original_native, "{game}");
        assert!(link_current(&fixture.install, game), "{game}");
        assert!(play_ready(&fixture).is_ok(), "{game}");

        // Both primary manifest files lost/corrupt while the link record and artifacts remain.
        fs::remove_file(&native_path).unwrap();
        write(&shared_path, b"{not json");
        assert!(!link_current(&fixture.install, game), "{game}");
        assert!(
            !launcher_core::platform::native_windows::native_ready(&fixture.install, game),
            "{game}: missing records are not ready"
        );
        let recovered = recover_windows_install_manifest(&fixture.install, game)
            .unwrap_or_else(|error| panic!("{game}: recovery should verify: {error}"));
        assert_eq!(
            recovered.link,
            native_manifest_from_bytes(&original_native).link
        );
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: record recovery completed: {:?}",
            report.error
        );
        assert_eq!(step_state(&report, "lift"), StepRunState::Skipped, "{game}");
        assert_eq!(step_state(&report, "link"), StepRunState::Done, "{game}");
        assert_eq!(runner.compile_sources(), Vec::<String>::new(), "{game}");
        assert_eq!(
            runner.link_calls(),
            0,
            "{game}: record recovery must not relink"
        );
        assert_eq!(
            runner.lift_calls(),
            0,
            "{game}: record recovery must not relift"
        );
        assert_eq!(fs::read(&native_path).unwrap(), original_native, "{game}");
        assert!(sidecar_path.is_file(), "{game}");
        assert!(shared_value_from(&shared_path)
            .get("windows_native_manifest")
            .is_some());
        assert!(link_current(&fixture.install, game));
        assert!(play_ready(&fixture).is_ok());

        // Tampered executable: recovery refuses; a failed relink cannot certify it, and the next
        // successful Setup relinks (reusing objects) instead of accepting the old artifact.
        let exe_path = fixture
            .install
            .join(format!("{}.exe", game.profile().executable));
        let mut tampered = fs::read(&exe_path).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x5a;
        write(&exe_path, &tampered);
        assert!(
            recover_windows_install_manifest(&fixture.install, game).is_err(),
            "{game}: tampered executable must not be recoverable"
        );
        assert!(!link_current(&fixture.install, game), "{game}");
        assert!(play_ready(&fixture).is_err(), "{game}");
        runner.clear();
        runner.fail_link.set(true);
        let report = re_setup(&fixture, &runner);
        assert_eq!(report.state, SetupRunState::Failed, "{game}");
        assert!(!link_current(&fixture.install, game), "{game}");
        assert!(play_ready(&fixture).is_err(), "{game}");
        runner.fail_link.set(false);
        runner.clear();
        let report = re_setup(&fixture, &runner);
        assert!(
            report.completed(),
            "{game}: tampered repair completed: {:?}",
            report.error
        );
        assert_eq!(runner.compile_sources(), Vec::<String>::new(), "{game}");
        assert_eq!(
            runner.link_calls(),
            1,
            "{game}: tampered artifact must relink"
        );
        assert!(link_current(&fixture.install, game), "{game}");
        assert!(play_ready(&fixture).is_ok(), "{game}");
    }

    std::env::remove_var("XC2_WINDOWS_PACKAGE_ROOT");
}

fn native_manifest_from_bytes(bytes: &[u8]) -> WindowsInstallManifest {
    WindowsInstallManifest::parse(bytes).unwrap()
}

fn shared_value_from(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
