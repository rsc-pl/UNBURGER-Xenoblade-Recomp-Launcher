// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic update lifecycle for both titles.
//!
//! These tests never reach the network and never touch a real installation. The release index is a
//! fake [`HttpClient`]; the Python patcher is a scripted [`CommandRunner`]. They cover the update
//! contract that the GUI relies on: a newer compatible release is found, a pinned or local install
//! reports a newer release without offering to replace it, a subtitle refresh keeps the player's
//! voice choice, and a failed apply leaves the previous installation intact.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use launcher_unburger::archive::inspect_archive;
use launcher_unburger::http::HttpClient;
use launcher_unburger::manager::{
    SelectedPackage, TranslationChoice, UnburgerPaths, UnburgerProvider,
};
use launcher_unburger::manifest::{read_unburger, write_unburger, VoiceRecord};
use launcher_unburger::patch::{CommandRunner, PatchCommand};
use launcher_unburger::profile::{
    CompatibilityContext, GithubAsset, GithubRelease, TARGET_BUILD_ID_40,
};
use launcher_unburger::update::{write_cache, UpdateAvailability, UpdatePolicy, CACHE_TTL_SECS};
use launcher_unburger::xb3::{
    read_manifest as read_xb3_manifest, write_manifest as write_xb3_manifest, Xb3Installed,
    Xb3Manifest, Xb3Paths, Xb3Provider, TARGET_BUILD_ID_40 as XB3_BUILD_ID_40,
};
use launcher_unburger::{REPO, XB3_REPO};

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

fn temp_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "ub-update-lifecycle-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn write_nso_main(exefs: &Path, bid: &str) {
    fs::create_dir_all(exefs).unwrap();
    let mut buf = vec![0u8; 0x100];
    buf[..4].copy_from_slice(b"NSO0");
    for (i, pair) in bid.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(pair).unwrap();
        buf[0x40 + i] = u8::from_str_radix(s, 16).unwrap();
    }
    fs::write(exefs.join("main"), buf).unwrap();
}

fn build_archive_with_bdat(dir: &Path, file: &str, bdat: &[u8], payload: &[u8]) -> PathBuf {
    let path = dir.join(file);
    let handle = File::create(&path).unwrap();
    let mut zip = zip::ZipWriter::new(handle);
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.add_directory("Xenoblade 2 Unburger SW2/", opts)
        .unwrap();
    zip.start_file("Xenoblade 2 Unburger SW2/romfs/ub/a_ms.bdat", opts)
        .unwrap();
    zip.write_all(bdat).unwrap();
    zip.start_file(
        format!("Xenoblade 2 Unburger SW2/exefs/{TARGET_BUILD_ID_40}.ips"),
        opts,
    )
    .unwrap();
    let mut ips = b"PATCH".to_vec();
    ips.extend_from_slice(&[0x00, 0x10, 0x00]);
    ips.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    ips.extend_from_slice(payload);
    ips.extend_from_slice(b"EOF");
    zip.write_all(&ips).unwrap();
    zip.finish().unwrap();
    path
}

fn build_voice_zip(path: &Path, json: &str) {
    let handle = File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(handle);
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("voice_subtitles/unburger_en.json", opts)
        .unwrap();
    zip.write_all(json.as_bytes()).unwrap();
    zip.finish().unwrap();
}

fn package(
    zip: &Path,
    bid: &str,
    release: Option<GithubRelease>,
    policy: UpdatePolicy,
) -> SelectedPackage {
    let validated = inspect_archive(zip, Some(bid)).unwrap();
    assert!(validated.compatible(), "{:?}", validated.reason);
    SelectedPackage {
        path: zip.to_path_buf(),
        release,
        asset: None,
        validated,
        source: if policy == UpdatePolicy::LocalArchive {
            "test-local".into()
        } else {
            "github-release".into()
        },
        skipped_newer: false,
        update_policy: policy,
    }
}

fn voice_asset(tag: &str) -> GithubAsset {
    GithubAsset {
        name: format!(
            "xenoblade-2-voice-subtitles-unburger-switch2-{}-.zip",
            tag.trim_start_matches('v')
        ),
        size: 1,
        browser_download_url: format!("https://example.invalid/voice-{tag}.zip"),
        digest: None,
        content_type: Some("application/zip".into()),
    }
}

fn release(tag: &str, assets: Vec<GithubAsset>) -> GithubRelease {
    GithubRelease {
        tag_name: tag.into(),
        name: Some(tag.into()),
        published_at: Some("2026-12-10T00:00:00Z".into()),
        body: None,
        draft: false,
        prerelease: false,
        assets,
    }
}

/// A fake release index. `releases` is `None` when the network should fail. `calls` is shared so a
/// test can read the request count after the transport has been boxed into the provider.
struct StubHttp {
    releases: Mutex<Option<Vec<GithubRelease>>>,
    voice_json: Option<String>,
    archives: Mutex<BTreeMap<String, Vec<u8>>>,
    calls: Arc<AtomicUsize>,
    downloads: Arc<AtomicUsize>,
}

impl StubHttp {
    fn online(releases: Vec<GithubRelease>, voice_json: Option<&str>) -> Self {
        Self::online_counted(releases, voice_json).0
    }

    fn online_counted(
        releases: Vec<GithubRelease>,
        voice_json: Option<&str>,
    ) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                releases: Mutex::new(Some(releases)),
                voice_json: voice_json.map(str::to_string),
                archives: Mutex::new(BTreeMap::new()),
                calls: Arc::clone(&calls),
                downloads: Arc::new(AtomicUsize::new(0)),
            },
            calls,
        )
    }

    fn with_archives(mut self, archives: BTreeMap<String, Vec<u8>>) -> Self {
        *self.archives.get_mut().unwrap() = archives;
        self
    }

    fn download_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.downloads)
    }

    fn offline() -> Self {
        Self {
            releases: Mutex::new(None),
            voice_json: None,
            archives: Mutex::new(BTreeMap::new()),
            calls: Arc::new(AtomicUsize::new(0)),
            downloads: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl HttpClient for StubHttp {
    fn get_text(&self, _url: &str) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.releases.lock().unwrap().as_ref() {
            Some(releases) => serde_json::to_string(releases).map_err(|error| error.to_string()),
            None => Err("the release index is unreachable".into()),
        }
    }

    fn download(&self, url: &str, destination: &Path) -> Result<u64, String> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        if let Some(bytes) = self.archives.lock().unwrap().get(url) {
            fs::write(destination, bytes).map_err(|error| error.to_string())?;
            return Ok(bytes.len() as u64);
        }
        let json = self
            .voice_json
            .as_ref()
            .ok_or_else(|| "the voice asset is unreachable".to_string())?;
        build_voice_zip(destination, json);
        Ok(1)
    }
}

/// A runner that answers in order and can fail a step. The empty answer is the patcher's
/// "nothing active" state.
struct ScriptedRunner {
    answers: Mutex<VecDeque<Result<String, String>>>,
}

impl ScriptedRunner {
    fn new(answers: Vec<Result<String, String>>) -> Self {
        Self {
            answers: Mutex::new(answers.into()),
        }
    }

    fn ok(hash: &str) -> Result<String, String> {
        Ok(format!(
            r#"{{"active":true,"modules":{{"main":"{hash}"}},"applied":[],"unmatched":[]}}"#
        ))
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&self, _command: &PatchCommand) -> Result<String, String> {
        self.answers.lock().unwrap().pop_front().unwrap_or_else(|| {
            Ok(r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#.into())
        })
    }
}

fn write_state(install: &Path, main_hash: &str) {
    let dir = install.join("build").join("exefs-patched");
    fs::create_dir_all(&dir).unwrap();
    let state = if main_hash.is_empty() {
        r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#.to_string()
    } else {
        format!(
            r#"{{"active":true,"modules":{{"main":"{main_hash}"}},"applied":[],"unmatched":[]}}"#
        )
    };
    fs::write(dir.join("m3_state.json"), state).unwrap();
}

fn seed_voice_record(install: &Path, json: &str) {
    let paths = UnburgerPaths::new(install, install.join("payload"));
    fs::create_dir_all(&paths.voice_subtitles).unwrap();
    fs::write(paths.voice_subtitles.join("unburger_en.json"), json).unwrap();
    let mut manifest = read_unburger(&paths.manifest);
    manifest.voice = Some(VoiceRecord {
        code: "unburger_en".into(),
        version: "v0.9.4".into(),
        asset_name: "xenoblade-2-voice-subtitles-unburger-switch2-0-9-4-.zip".into(),
        asset_url: "https://example.invalid/voice-v0.9.4.zip".into(),
        archive_sha256: "0".repeat(64),
        json_sha256: "0".repeat(64),
        enabled: true,
        installed_at: "2026-12-04T00:00:00Z".into(),
    });
    write_unburger(&paths.manifest, &manifest).unwrap();
    launcher_unburger::mods_ini::set_key(&paths.ini, "xc2", "voice_subtitles", "true").unwrap();
    launcher_unburger::mods_ini::set_key(&paths.ini, "xc2", "voice_lang", "unburger_en").unwrap();
}

fn ini_value(install: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(install.join("nxrt.ini")).ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == key).then(|| value.trim().to_string())
    })
}

fn xc2_translation_asset(tag: &str) -> GithubAsset {
    let version = tag.trim_start_matches('v').replace('.', "-");
    GithubAsset {
        name: format!("Xenoblade-2-Unburger-SW2-{version}.zip"),
        size: 1,
        browser_download_url: format!("https://example.invalid/xc2-{tag}.zip"),
        digest: None,
        content_type: Some("application/zip".into()),
    }
}

fn xb3_translation_asset(tag: &str) -> GithubAsset {
    let version = tag.trim_start_matches('v');
    GithubAsset {
        name: format!("Xenoblade-3-Unburger-SW2-{version}.zip"),
        size: 1,
        browser_download_url: format!("https://example.invalid/xb3-{tag}.zip"),
        digest: None,
        content_type: Some("application/zip".into()),
    }
}

fn xb3_manifest_with(policy: UpdatePolicy) -> Xb3Manifest {
    let installed = Xb3Installed {
        version: "v0.5.0".into(),
        release_tag: "v0.5.0".into(),
        asset_name: "Xenoblade-3-Unburger-Switch2-0.5.0.zip".into(),
        source: "github-release".into(),
        archive_sha256: "0".repeat(64),
        archive_bytes: 1,
        payload_sha256: "0".repeat(64),
        romfs_sha256: "0".repeat(64),
        ips: Vec::new(),
        target_build_id: XB3_BUILD_ID_40.into(),
        game_version: "3.0.0".into(),
        mod_name: "UNBURGER".into(),
        enabled: true,
        required_language: "Japanese".into(),
        bdat_files: 1,
        sortkey_present: true,
        installed_at: "2026-12-04T00:00:00Z".into(),
        update_policy: policy,
    };
    Xb3Manifest {
        schema: 1,
        provider: XB3_REPO.into(),
        repo_url: launcher_unburger::XB3_REPO_URL.into(),
        target_game_version: "3.0.0".into(),
        target_build_id: XB3_BUILD_ID_40.into(),
        installed: Some(installed),
        previous: None,
        language: Default::default(),
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[test]
fn subtitle_refresh_keeps_the_voice_language_and_activation() {
    let root = temp_root("subs");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();

    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(
        install.join("nxrt.ini"),
        "[system]\nlanguage = Japanese\n[mods]\norder = UNBURGER\n",
    )
    .unwrap();

    let first = build_archive_with_bdat(&archives, "first.zip", b"BDATDATA", &[0xaa, 0xbb]);
    let second = build_archive_with_bdat(&archives, "second.zip", b"BDATDATA-v2", &[0xaa, 0xbb]);
    let old_json = r#"{"cues":{"old":{"text_full":"old"}}}"#;
    let new_json = r#"{"cues":{"new":{"text_full":"new"}}}"#;

    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(StubHttp::online(
            vec![release("v0.9.5", vec![voice_asset("v0.9.5")])],
            Some(new_json),
        )),
        Box::new(ScriptedRunner::new(vec![ScriptedRunner::ok("hash1")])),
        true,
    );
    provider.set_native_zig_available(true);

    let _ctx = CompatibilityContext::xc2_301(&bid);
    let first_pkg = package(&first, &bid, None, UpdatePolicy::LocalArchive);
    provider.install(&first_pkg, true).unwrap();
    write_state(&install, "hash1");
    seed_voice_record(&install, old_json);

    // A translation-only update must refresh the subtitle JSON from the same release while the
    // player's voice language and the activation flag remain untouched.
    let second_pkg = package(
        &second,
        &bid,
        Some(release("v0.9.5", vec![voice_asset("v0.9.5")])),
        UpdatePolicy::LatestCompatible,
    );
    let outcome = provider.update(&second_pkg, true, false).unwrap();
    assert!(outcome.installed.enabled);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);

    let json =
        fs::read_to_string(install.join("voice_subtitles").join("unburger_en.json")).unwrap();
    assert!(json.contains("\"new\""), "{json}");
    assert_eq!(
        ini_value(&install, "voice_lang").as_deref(),
        Some("unburger_en")
    );
    assert_eq!(
        ini_value(&install, "voice_subtitles").as_deref(),
        Some("true")
    );
    assert_eq!(
        read_unburger(&install.join("build/install-manifest.json"))
            .voice
            .unwrap()
            .version,
        "v0.9.5"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_failed_subtitle_refresh_keeps_the_previous_pack_and_warns() {
    let root = temp_root("subs-fail");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();

    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(
        install.join("nxrt.ini"),
        "[system]\nlanguage = Japanese\n[mods]\norder = UNBURGER\n",
    )
    .unwrap();

    let first = build_archive_with_bdat(&archives, "first.zip", b"BDATDATA", &[0xaa, 0xbb]);
    let second = build_archive_with_bdat(&archives, "second.zip", b"BDATDATA-v2", &[0xaa, 0xbb]);
    let old_json = r#"{"cues":{"old":{"text_full":"old"}}}"#;

    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(StubHttp::offline()),
        Box::new(ScriptedRunner::new(vec![ScriptedRunner::ok("hash1")])),
        true,
    );
    provider.set_native_zig_available(true);

    let _ctx = CompatibilityContext::xc2_301(&bid);
    provider
        .install(
            &package(&first, &bid, None, UpdatePolicy::LocalArchive),
            true,
        )
        .unwrap();
    write_state(&install, "hash1");
    seed_voice_record(&install, old_json);

    let second_pkg = package(
        &second,
        &bid,
        Some(release("v0.9.5", vec![voice_asset("v0.9.5")])),
        UpdatePolicy::LatestCompatible,
    );
    let outcome = provider.update(&second_pkg, true, false).unwrap();
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("voice-subtitle pack was kept")),
        "{:?}",
        outcome.warnings
    );
    let json =
        fs::read_to_string(install.join("voice_subtitles").join("unburger_en.json")).unwrap();
    assert_eq!(json, old_json, "a failed refresh must keep the old pack");
    assert_eq!(
        ini_value(&install, "voice_lang").as_deref(),
        Some("unburger_en")
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_failed_patch_keeps_the_previous_installation() {
    let root = temp_root("failed-apply");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();

    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(
        install.join("nxrt.ini"),
        "[system]\nlanguage = Japanese\n[mods]\norder = UNBURGER\n",
    )
    .unwrap();

    let first = build_archive_with_bdat(&archives, "first.zip", b"BDATDATA", &[0xaa, 0xbb]);
    // A different effective IPS makes the update take the full transactional install path.
    let second = build_archive_with_bdat(&archives, "second.zip", b"BDATDATA-v2", &[0xcc, 0xdd]);

    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(StubHttp::offline()),
        Box::new(ScriptedRunner::new(vec![
            ScriptedRunner::ok("hash1"),
            Err("simulated patcher failure".into()),
        ])),
        true,
    );
    provider.set_native_zig_available(true);

    let _ctx = CompatibilityContext::xc2_301(&bid);
    provider
        .install(
            &package(&first, &bid, None, UpdatePolicy::LocalArchive),
            true,
        )
        .unwrap();
    write_state(&install, "hash1");

    let second_pkg = package(&second, &bid, None, UpdatePolicy::LatestCompatible);
    let error = provider.update(&second_pkg, true, false).unwrap_err();
    assert!(
        error.contains("applying the UNBURGER IPS failed"),
        "{error}"
    );

    // The archive was rejected after staging, so the previous RomFS, its manifest version and
    // the enabled state must all survive.
    assert_eq!(
        fs::read(install.join("mods/UNBURGER/romfs/ub/a_ms.bdat")).unwrap(),
        b"BDATDATA"
    );
    let manifest = read_unburger(&install.join("build/install-manifest.json"));
    let installed = manifest
        .installed
        .expect("the previous install is still recorded");
    assert_eq!(installed.version, "local");
    assert!(installed.enabled);
    assert_eq!(ini_value(&install, "language").as_deref(), Some("Japanese"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_update_reports_policy_from_the_record_and_keeps_discovery_separate() {
    let root = temp_root("check-policy");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();

    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(install.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();

    let archive = build_archive_with_bdat(&archives, "release.zip", b"BDATDATA", &[0xaa, 0xbb]);
    let http = StubHttp::online(
        vec![release(
            "v0.9.5",
            vec![GithubAsset {
                name: "Xenoblade-2-Unburger-SW2-0-9.5.zip".into(),
                size: 1,
                browser_download_url: "https://example.invalid/pkg.zip".into(),
                digest: None,
                content_type: Some("application/zip".into()),
            }],
        )],
        None,
    );
    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(http),
        Box::new(ScriptedRunner::new(vec![
            ScriptedRunner::ok("hash1"),
            ScriptedRunner::ok("hash1"),
            ScriptedRunner::ok("hash1"),
        ])),
        true,
    );
    provider.set_native_zig_available(true);

    // No manifest: nothing to check and no network traffic.
    let not_installed = provider.check_update(true, 100);
    assert!(matches!(
        not_installed.availability,
        UpdateAvailability::NotInstalled
    ));

    // A local archive keeps its record but still discovers the newer official release.
    provider
        .install(
            &package(&archive, &bid, None, UpdatePolicy::LocalArchive),
            true,
        )
        .unwrap();
    write_state(&install, "hash1");
    let local = provider.check_update(true, 100);
    assert!(matches!(
        local.availability,
        UpdateAvailability::LocalArchive {
            latest: Some(_),
            ..
        }
    ));
    assert!(!local.update_available());

    // A pinned install keeps its tag even when a newer release exists, and reports that release
    // without offering it.
    provider
        .install(
            &package(
                &archive,
                &bid,
                Some(release("v0.9.4", Vec::new())),
                UpdatePolicy::Pinned("v0.9.4".into()),
            ),
            true,
        )
        .unwrap();
    let pinned = provider.check_update(true, 100);
    assert!(matches!(
        pinned.availability,
        UpdateAvailability::Pinned {
            latest: Some(_),
            ..
        }
    ));
    assert_eq!(pinned.latest.as_deref(), Some("v0.9.5"));

    // A following install does fetch and finds the newer compatible release.
    provider
        .install(
            &package(
                &archive,
                &bid,
                Some(release("v0.9.4", Vec::new())),
                UpdatePolicy::LatestCompatible,
            ),
            true,
        )
        .unwrap();
    let available = provider.check_update(true, 100);
    assert_eq!(available.update_tag(), Some("v0.9.5"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn xb3_discovery_accepts_the_real_v060_sw2_release() {
    let root = temp_root("xb3-v060");
    let paths = Xb3Paths::new(root.join("game"));
    fs::create_dir_all(paths.install_root.join("exefs")).unwrap();
    write_xb3_manifest(
        &paths.manifest,
        &xb3_manifest_with(UpdatePolicy::LatestCompatible),
    )
    .unwrap();

    let releases = vec![release(
        "V0.6.0",
        vec![
            GithubAsset {
                name: "Xenoblade-3-Unburger-SW1-0-6.0.zip".into(),
                size: 4280761,
                browser_download_url: "https://example.invalid/sw1.zip".into(),
                digest: None,
                content_type: Some("application/zip".into()),
            },
            GithubAsset {
                name: "Xenoblade-3-Unburger-SW2-0-6.0.zip".into(),
                size: 4295370,
                browser_download_url: "https://example.invalid/sw2.zip".into(),
                digest: None,
                content_type: Some("application/zip".into()),
            },
        ],
    )];
    let provider = Xb3Provider::with_io(
        paths,
        "python3",
        root.join("payload"),
        Box::new(StubHttp::online(releases, None)),
        Box::new(ScriptedRunner::new(Vec::new())),
    );
    let check = provider.check_update(true, 10);
    assert_eq!(check.update_tag(), Some("V0.6.0"));
    assert!(check.error.is_none());
    assert!(check.update_available());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn xb3_check_update_follows_the_stored_policy() {
    let root = temp_root("xb3-check");
    let paths = Xb3Paths::new(root.join("game"));
    fs::create_dir_all(paths.install_root.join("exefs")).unwrap();

    let installed = Xb3Installed {
        version: "v0.5.0".into(),
        release_tag: "v0.5.0".into(),
        asset_name: "Xenoblade-3-Unburger-Switch2-0.5.0.zip".into(),
        source: "test-local".into(),
        archive_sha256: "0".repeat(64),
        archive_bytes: 1,
        payload_sha256: "0".repeat(64),
        romfs_sha256: "0".repeat(64),
        ips: Vec::new(),
        target_build_id: XB3_BUILD_ID_40.into(),
        game_version: "3.0.0".into(),
        mod_name: "UNBURGER".into(),
        enabled: true,
        required_language: "Japanese".into(),
        bdat_files: 1,
        sortkey_present: true,
        installed_at: "2026-12-04T00:00:00Z".into(),
        update_policy: UpdatePolicy::LocalArchive,
    };
    let manifest = Xb3Manifest {
        schema: 1,
        provider: launcher_unburger::XB3_REPO.into(),
        repo_url: launcher_unburger::XB3_REPO_URL.into(),
        target_game_version: "3.0.0".into(),
        target_build_id: XB3_BUILD_ID_40.into(),
        installed: Some(installed),
        previous: None,
        language: Default::default(),
    };
    write_xb3_manifest(&paths.manifest, &manifest).unwrap();

    let provider = Xb3Provider::with_io(
        paths.clone(),
        "python3",
        root.join("payload"),
        Box::new(StubHttp::online(
            vec![release("v0.5.1", vec![xb3_translation_asset("v0.5.1")])],
            None,
        )),
        Box::new(ScriptedRunner::new(Vec::new())),
    );
    let check = provider.check_update(true, 100);
    assert!(matches!(
        check.availability,
        UpdateAvailability::LocalArchive {
            latest: Some(_),
            ..
        }
    ));
    assert_eq!(check.latest.as_deref(), Some("v0.5.1"));
    assert!(!check.update_available());
    assert!(check.error.is_none());
    assert_eq!(
        read_xb3_manifest(&paths.manifest)
            .installed
            .unwrap()
            .version,
        "v0.5.0"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn xc2_update_checks_fetch_only_when_the_cache_cannot_answer() {
    let root = temp_root("xc2-lazy-cache");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();

    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(install.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();

    let newer = release("v0.9.5", vec![xc2_translation_asset("v0.9.5")]);
    let archive = build_archive_with_bdat(&archives, "release.zip", b"BDATDATA", &[0xaa, 0xbb]);
    let (http, calls) = StubHttp::online_counted(vec![newer.clone()], None);
    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(http),
        Box::new(ScriptedRunner::new(vec![ScriptedRunner::ok("hash1")])),
        true,
    );
    provider.set_native_zig_available(true);
    let paths = UnburgerPaths::new(&install, &payload_root);
    provider
        .install(
            &package(
                &archive,
                &bid,
                Some(release("v0.9.4", Vec::new())),
                UpdatePolicy::LatestCompatible,
            ),
            true,
        )
        .unwrap();
    write_state(&install, "hash1");
    write_cache(
        &paths.work.join("update-check-xc2.json"),
        REPO,
        &[newer],
        100,
    )
    .unwrap();

    // A fresh automatic cache answers without touching the release index.
    let fresh = provider.check_update(false, 150);
    assert!(fresh.from_cache);
    assert_eq!(fresh.update_tag(), Some("v0.9.5"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // A manual check bypasses the cache and performs one request.
    let manual = provider.check_update(true, 150);
    assert!(!manual.from_cache);
    assert_eq!(manual.update_tag(), Some("v0.9.5"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // An expired automatic cache performs the next request.
    let expired = provider.check_update(false, 150 + CACHE_TTL_SECS + 1);
    assert!(!expired.from_cache);
    assert_eq!(expired.update_tag(), Some("v0.9.5"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // A failed refresh keeps a cached available release; it does not become up to date.
    let offline = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(StubHttp::offline()),
        Box::new(ScriptedRunner::new(Vec::new())),
        true,
    );
    let failed = offline.check_update(true, 150 + CACHE_TTL_SECS + 2);
    assert_eq!(failed.update_tag(), Some("v0.9.5"));
    assert!(failed.from_cache);
    assert!(failed.error.is_some());

    // A pinned installation reports the newer release but never offers it, and a fresh cache can
    // answer without another request.
    let manifest_path = paths.manifest.clone();
    let mut manifest = read_unburger(&manifest_path);
    manifest.installed.as_mut().unwrap().update_policy = UpdatePolicy::Pinned("v0.9.4".into());
    write_unburger(&manifest_path, &manifest).unwrap();
    let pinned = provider.check_update(false, 150 + CACHE_TTL_SECS + 3);
    assert!(matches!(
        pinned.availability,
        UpdateAvailability::Pinned { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // A local archive reports the newer release but never offers it, with the fresh cache still
    // answering without another request.
    manifest.installed.as_mut().unwrap().update_policy = UpdatePolicy::LocalArchive;
    write_unburger(&manifest_path, &manifest).unwrap();
    let local = provider.check_update(false, 150 + CACHE_TTL_SECS + 4);
    assert!(matches!(
        local.availability,
        UpdateAvailability::LocalArchive { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn xb3_update_checks_fetch_only_when_the_cache_cannot_answer() {
    let root = temp_root("xb3-lazy-cache");
    let paths = Xb3Paths::new(root.join("game"));
    fs::create_dir_all(paths.install_root.join("exefs")).unwrap();
    write_xb3_manifest(
        &paths.manifest,
        &xb3_manifest_with(UpdatePolicy::LatestCompatible),
    )
    .unwrap();

    let newer = release("v0.5.1", vec![xb3_translation_asset("v0.5.1")]);
    write_cache(
        &paths.work.join("update-check-xc3.json"),
        XB3_REPO,
        std::slice::from_ref(&newer),
        100,
    )
    .unwrap();
    let (http, calls) = StubHttp::online_counted(vec![newer], None);
    let provider = Xb3Provider::with_io(
        paths.clone(),
        "python3",
        root.join("payload"),
        Box::new(http),
        Box::new(ScriptedRunner::new(Vec::new())),
    );

    let fresh = provider.check_update(false, 150);
    assert!(fresh.from_cache);
    assert_eq!(fresh.update_tag(), Some("v0.5.1"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let manual = provider.check_update(true, 150);
    assert!(!manual.from_cache);
    assert_eq!(manual.update_tag(), Some("v0.5.1"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let expired = provider.check_update(false, 150 + CACHE_TTL_SECS + 1);
    assert!(!expired.from_cache);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // A failed refresh keeps the previously known release instead of erasing it.
    let offline = Xb3Provider::with_io(
        paths.clone(),
        "python3",
        root.join("payload"),
        Box::new(StubHttp::offline()),
        Box::new(ScriptedRunner::new(Vec::new())),
    );
    let failed = offline.check_update(true, 150 + CACHE_TTL_SECS + 2);
    assert_eq!(failed.update_tag(), Some("v0.5.1"));
    assert!(failed.from_cache);
    assert!(failed.error.is_some());

    write_xb3_manifest(
        &paths.manifest,
        &xb3_manifest_with(UpdatePolicy::Pinned("v0.5.0".into())),
    )
    .unwrap();
    let pinned = provider.check_update(false, 150 + CACHE_TTL_SECS + 3);
    assert!(matches!(
        pinned.availability,
        UpdateAvailability::Pinned { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    write_xb3_manifest(
        &paths.manifest,
        &xb3_manifest_with(UpdatePolicy::LocalArchive),
    )
    .unwrap();
    let local = provider.check_update(false, 150 + CACHE_TTL_SECS + 4);
    assert!(matches!(
        local.availability,
        UpdateAvailability::LocalArchive { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let _ = fs::remove_dir_all(&root);
}

fn xc2_official_asset(tag: &str, name: &str, bytes: &[u8]) -> GithubAsset {
    GithubAsset {
        name: name.into(),
        size: bytes.len() as u64,
        browser_download_url: format!(
            "https://github.com/rsc-pl/Xenoblade-2-Unburger/releases/download/{tag}/{name}"
        ),
        digest: None,
        content_type: Some("application/zip".into()),
    }
}

fn xc2_cached_download_path(install: &Path, tag: &str, asset: &str) -> PathBuf {
    UnburgerPaths::new(install, install.join("payload"))
        .work
        .join("downloads")
        .join(tag)
        .join(asset)
}

#[test]
fn xc2_force_select_bypasses_discovery_and_download_caches_for_a_replaced_asset() {
    let root = temp_root("force-cache-bypass");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();
    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(install.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();

    let old = build_archive_with_bdat(&archives, "old.zip", b"BDAT-OLD", &[0xaa, 0xbb]);
    let new = build_archive_with_bdat(&archives, "new.zip", b"BDAT-NEW", &[0xaa, 0xbb]);
    let old_bytes = fs::read(&old).unwrap();
    let new_bytes = fs::read(&new).unwrap();
    let asset_name = "Xenoblade-2-Unburger-SW2-0-9-4.zip";
    let cached = xc2_cached_download_path(&install, "v0.9.4", asset_name);
    fs::create_dir_all(cached.parent().unwrap()).unwrap();
    fs::write(&cached, &old_bytes).unwrap();

    let asset = xc2_official_asset("v0.9.4", asset_name, &new_bytes);
    let releases = vec![release("v0.9.4", vec![asset.clone()])];
    let (http, calls) = StubHttp::online_counted(releases, None);
    let downloads = http.download_counter();
    let mut catalog = BTreeMap::new();
    catalog.insert(asset.browser_download_url.clone(), new_bytes.clone());
    let http = http.with_archives(catalog);
    let provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(http),
        Box::new(ScriptedRunner::new(Vec::new())),
        true,
    );
    let ctx = CompatibilityContext::xc2_301(&bid);
    let selected = provider
        .select(&TranslationChoice::ForceLatest, &ctx)
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "discovery cache was used");
    assert_eq!(
        downloads.load(Ordering::SeqCst),
        1,
        "download cache was used"
    );
    assert_eq!(fs::read(&selected.path).unwrap(), new_bytes);
    assert_ne!(fs::read(&selected.path).unwrap(), old_bytes);
    assert!(selected
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("force-"));
    assert_eq!(selected.release.unwrap().tag_name, "v0.9.4");
    assert_eq!(selected.update_policy, UpdatePolicy::LatestCompatible);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn xc2_force_update_repairs_a_corrupt_install_and_reuses_unchanged_ips() {
    let root = temp_root("force-repair");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();
    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(install.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();

    let old = build_archive_with_bdat(&archives, "old.zip", b"BDAT-OLD", &[0xaa, 0xbb]);
    let new = build_archive_with_bdat(&archives, "new.zip", b"BDAT-NEW", &[0xaa, 0xbb]);
    let new_bytes = fs::read(&new).unwrap();
    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(StubHttp::online(Vec::new(), None)),
        Box::new(ScriptedRunner::new(vec![ScriptedRunner::ok("hash1")])),
        true,
    );
    provider.set_native_zig_available(true);
    provider
        .install(
            &package(
                &old,
                &bid,
                Some(release("v0.9.4", Vec::new())),
                UpdatePolicy::LatestCompatible,
            ),
            true,
        )
        .unwrap();
    write_state(&install, "hash1");

    // A corrupt payload is repaired by the same fresh package without changing the IPS set.
    let paths = UnburgerPaths::new(&install, &payload_root);
    fs::write(paths.mod_dir.join("romfs/ub/a_ms.bdat"), b"CORRUPT").unwrap();
    let asset_name = "Xenoblade-2-Unburger-SW2-0-9-4.zip";
    let asset = xc2_official_asset("v0.9.4", asset_name, &new_bytes);
    let releases = vec![release("v0.9.4", vec![asset.clone()])];
    let (http, _calls) = StubHttp::online_counted(releases, None);
    let mut catalog = BTreeMap::new();
    catalog.insert(asset.browser_download_url.clone(), new_bytes.clone());
    let provider = UnburgerProvider::with_io(
        paths.clone(),
        "python3",
        Box::new(http.with_archives(catalog)),
        Box::new(ScriptedRunner::new(Vec::new())),
        true,
    );
    let ctx = CompatibilityContext::xc2_301(&bid);
    let selected = provider
        .select(&TranslationChoice::ForceLatest, &ctx)
        .unwrap();
    let outcome = provider.update(&selected, true, true).unwrap();
    assert_eq!(
        fs::read(paths.mod_dir.join("romfs/ub/a_ms.bdat")).unwrap(),
        b"BDAT-NEW"
    );
    assert!(outcome.changed_modules.is_empty());
    assert_eq!(
        outcome.installed.compile_state,
        launcher_unburger::manifest::CompileState::NotRequired
    );
    assert_eq!(
        outcome.installed.link_state,
        launcher_unburger::manifest::LinkState::NotRequired
    );
    assert!(outcome.installed.enabled);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn xc2_force_update_of_identical_content_does_not_require_recompile() {
    let root = temp_root("force-identical");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();
    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(install.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();

    let archive = build_archive_with_bdat(&archives, "same.zip", b"BDAT-SAME", &[0xaa, 0xbb]);
    let same_bytes = fs::read(&archive).unwrap();
    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(StubHttp::online(Vec::new(), None)),
        Box::new(ScriptedRunner::new(vec![ScriptedRunner::ok("hash1")])),
        true,
    );
    provider.set_native_zig_available(true);
    provider
        .install(
            &package(
                &archive,
                &bid,
                Some(release("v0.9.4", Vec::new())),
                UpdatePolicy::LatestCompatible,
            ),
            true,
        )
        .unwrap();
    write_state(&install, "hash1");

    let asset_name = "Xenoblade-2-Unburger-SW2-0-9-4.zip";
    let asset = xc2_official_asset("v0.9.4", asset_name, &same_bytes);
    let releases = vec![release("v0.9.4", vec![asset.clone()])];
    let (http, _calls) = StubHttp::online_counted(releases, None);
    let mut catalog = BTreeMap::new();
    catalog.insert(asset.browser_download_url.clone(), same_bytes);
    let provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(http.with_archives(catalog)),
        Box::new(ScriptedRunner::new(Vec::new())),
        true,
    );
    let ctx = CompatibilityContext::xc2_301(&bid);
    let selected = provider
        .select(&TranslationChoice::ForceLatest, &ctx)
        .unwrap();
    let outcome = provider.update(&selected, true, true).unwrap();
    assert!(outcome.changed_modules.is_empty());
    assert_eq!(outcome.installed.version, "v0.9.4");
    assert_eq!(
        outcome.installed.compile_state,
        launcher_unburger::manifest::CompileState::NotRequired
    );
    assert_eq!(
        outcome.installed.link_state,
        launcher_unburger::manifest::LinkState::NotRequired
    );
    let _ = fs::remove_dir_all(&root);
}
