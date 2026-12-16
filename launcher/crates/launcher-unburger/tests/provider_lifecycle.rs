// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end provider lifecycle against a synthetic dump and the real upstream patch bridge.
//!
//! The Python patcher is replaced by a queueing fake so the test exercises the provider's
//! transactional install, manifest, language and incremental-plan logic without a game dump.
//! The real command construction and JSON parsing are covered in `patch.rs` unit tests, and the
//! real archives in `real_assets.rs`.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use launcher_unburger::archive::inspect_archive;
use launcher_unburger::manager::{
    ChangeRequest, SelectedPackage, TranslationChoice, UnburgerPaths, UnburgerProvider,
};
use launcher_unburger::manifest::{read_unburger, CompileState, LinkState};
use launcher_unburger::mods_ini::{read_language, LanguageRestore};
use launcher_unburger::patch::{CommandRunner, PatchCommand};
use launcher_unburger::profile::{CompatibilityContext, TARGET_BUILD_ID_40, TARGET_GAME_VERSION};
use launcher_unburger::update::UpdatePolicy;

struct QueueRunner {
    states: Mutex<VecDeque<String>>,
}

impl QueueRunner {
    fn new(states: &[&str]) -> Self {
        Self {
            states: Mutex::new(states.iter().map(|s| s.to_string()).collect()),
        }
    }
}

impl CommandRunner for QueueRunner {
    fn run(&self, _command: &PatchCommand) -> Result<String, String> {
        Ok(self.states.lock().unwrap().pop_front().unwrap_or_else(|| {
            r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#.into()
        }))
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ub-lifecycle-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn write_nso_main(exefs: &Path, bid: &str) {
    fs::create_dir_all(exefs).unwrap();
    let mut buf = vec![0u8; 0x100];
    buf[..4].copy_from_slice(b"NSO0");
    // The NSO header stores the 32-byte Build ID raw, not as ASCII hex.
    for (i, pair) in bid.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(pair).unwrap();
        buf[0x40 + i] = u8::from_str_radix(s, 16).unwrap();
    }
    fs::write(exefs.join("main"), buf).unwrap();
}

fn build_archive(dir: &Path, file: &str, payload: &[u8]) -> PathBuf {
    build_archive_with_bdat(dir, file, b"BDATDATA", payload)
}

fn build_archive_with_bdat(dir: &Path, file: &str, bdat: &[u8], payload: &[u8]) -> PathBuf {
    let p = dir.join(file);
    let f = File::create(&p).unwrap();
    let mut z = zip::ZipWriter::new(f);
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.add_directory("Xenoblade 2 Unburger SW2/", opts).unwrap();
    z.start_file("Xenoblade 2 Unburger SW2/romfs/ub/a_ms.bdat", opts)
        .unwrap();
    z.write_all(bdat).unwrap();
    z.start_file(
        format!("Xenoblade 2 Unburger SW2/exefs/{TARGET_BUILD_ID_40}.ips"),
        opts,
    )
    .unwrap();
    let mut ips = b"PATCH".to_vec();
    ips.extend_from_slice(&[0x00, 0x10, 0x00]);
    ips.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    ips.extend_from_slice(payload);
    ips.extend_from_slice(b"EOF");
    z.write_all(&ips).unwrap();
    z.finish().unwrap();
    p
}

fn package(zip: &Path, bid: &str) -> SelectedPackage {
    let validated = inspect_archive(zip, Some(bid)).unwrap();
    assert!(validated.compatible(), "{:?}", validated.reason);
    SelectedPackage {
        path: zip.to_path_buf(),
        release: None,
        asset: None,
        validated,
        source: "test-local".into(),
        skipped_newer: false,
        update_policy: UpdatePolicy::LocalArchive,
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

#[test]
fn install_plan_disable_enable_update_rollback_and_uninstall() {
    let root = temp_root("flow");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archives = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archives).unwrap();

    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(
        install.join("nxrt.ini"),
        "[system]\nlanguage = English\nregion = Europe\n[mods]\norder = Other\n",
    )
    .unwrap();
    fs::create_dir_all(install.join("mods/Other/romfs/ub")).unwrap();
    fs::write(install.join("mods/Other/romfs/ub/other.bdat"), b"other").unwrap();
    fs::create_dir_all(install.join("save")).unwrap();
    fs::write(install.join("save/slot1.sav"), b"save").unwrap();

    let first = build_archive(&archives, "first.zip", &[0xaa, 0xbb]);
    let second = build_archive(&archives, "second.zip", &[0xcc, 0xdd]);
    // Same IPS bytes, different RomFS payload: a translation-only update.
    let third = build_archive_with_bdat(&archives, "third.zip", b"BDATDATA-v2", &[0xaa, 0xbb]);

    let mut provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(launcher_unburger::http::UreqHttp),
        Box::new(QueueRunner::new(&[
            // install
            r#"{"active":true,"modules":{"main":"hash1"},"applied":[],"unmatched":[]}"#,
            // disable (mod no longer contributes the patch)
            r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#,
            // enable
            r#"{"active":true,"modules":{"main":"hash1"},"applied":[],"unmatched":[]}"#,
            // update to the second IPS
            r#"{"active":true,"modules":{"main":"hash2"},"applied":[],"unmatched":[]}"#,
            // rollback to the first cached archive
            r#"{"active":true,"modules":{"main":"hash1"},"applied":[],"unmatched":[]}"#,
            // uninstall
            r#"{"active":false,"modules":{},"applied":[],"unmatched":[]}"#,
        ])),
        true,
    );
    provider.set_native_zig_available(true);

    let pkg1 = package(&first, &bid);
    let ctx = CompatibilityContext::xc2_301(&bid);
    assert_eq!(ctx.game_version, TARGET_GAME_VERSION);
    let outcome = provider.install(&pkg1, true).unwrap();
    assert_eq!(outcome.changed_modules, vec!["main"]);
    assert_eq!(outcome.installed.compile_state, CompileState::Pending);
    assert_eq!(
        outcome.language_restore,
        LanguageRestore::Restore("English".into())
    );

    let mods = install.join("mods").join("UNBURGER");
    assert!(mods.join("romfs/ub/a_ms.bdat").is_file());
    assert!(mods
        .join("exefs")
        .join(format!("{TARGET_BUILD_ID_40}.ips"))
        .is_file());
    assert_eq!(
        read_language(&install.join("nxrt.ini")).as_deref(),
        Some("Japanese")
    );
    let manifest = read_unburger(&install.join("build/install-manifest.json"));
    let installed = manifest.installed.clone().unwrap();
    assert!(installed.enabled);
    assert!(installed.target_build_id.eq_ignore_ascii_case(&bid));
    assert_eq!(installed.ips.len(), 1);
    assert!(provider.validate().ok, "{:?}", provider.validate().issues);
    // The fake did not write m3_state; write what the real patcher would have written.
    write_state(&install, "hash1");

    // A translation-only update keeps the identical IPS and must not re-lift.
    let same = provider
        .plan_change(&ChangeRequest::Update {
            package: package(&first, &bid),
            enable: true,
        })
        .unwrap();
    assert!(same.translation_only);
    assert!(!same.requires_relift);
    assert!(same.affected_modules.is_empty());
    assert!(same.warnings.iter().any(|w| w.contains("translation-only")));

    // A translation-only update replaces RomFS without touching the patched ExeFS or its build.
    let third_pkg = package(&third, &bid);
    let third_sha = third_pkg.validated.archive_sha256.clone();
    let translation_update = provider.update(&third_pkg, true, false).unwrap();
    assert!(translation_update.changed_modules.is_empty());
    assert_eq!(
        translation_update.installed.compile_state,
        CompileState::NotRequired
    );
    assert_eq!(
        translation_update.installed.link_state,
        LinkState::NotRequired
    );
    assert_eq!(
        fs::read(mods.join("romfs/ub/a_ms.bdat")).unwrap(),
        b"BDATDATA-v2"
    );
    assert!(install.join("mods/Other/romfs/ub/other.bdat").is_file());
    assert!(install.join("save/slot1.sav").is_file());

    // A changed IPS invalidates exactly the module named by the patch.
    let changed = provider
        .plan_change(&ChangeRequest::Update {
            package: package(&second, &bid),
            enable: true,
        })
        .unwrap();
    assert!(!changed.translation_only);
    assert!(changed.requires_relift);
    assert_eq!(changed.affected_modules, vec!["main"]);
    assert!(changed
        .stale_artifacts
        .iter()
        .any(|p| p.ends_with("build/lift/main")));

    let disabled = provider.disable().unwrap();
    write_state(&install, "");
    assert!(!disabled.installed.enabled);
    assert_eq!(disabled.changed_modules, vec!["main"]);
    assert_eq!(
        disabled.language_restore,
        LanguageRestore::Restore("English".into())
    );

    let enabled = provider.enable().unwrap();
    write_state(&install, "hash1");
    assert!(enabled.installed.enabled);
    assert_eq!(enabled.changed_modules, vec!["main"]);
    assert_eq!(
        read_language(&install.join("nxrt.ini")).as_deref(),
        Some("Japanese")
    );

    // Update to the second archive, then roll back to the cached first one.
    let updated = provider.install(&package(&second, &bid), true).unwrap();
    assert_eq!(updated.changed_modules, vec!["main"]);
    assert!(read_unburger(&install.join("build/install-manifest.json"))
        .previous
        .is_some());
    let rolled = provider.rollback(true).unwrap();
    assert_eq!(rolled.installed.archive_sha256, third_sha);
    assert_eq!(
        read_unburger(&install.join("build/install-manifest.json"))
            .installed
            .unwrap()
            .archive_sha256,
        rolled.installed.archive_sha256
    );

    let decision = provider.uninstall(true).unwrap();
    assert_eq!(decision, LanguageRestore::Restore("English".into()));
    assert!(!mods.exists());
    assert!(install.join("mods/Other/romfs/ub/other.bdat").is_file());
    assert!(install.join("save/slot1.sav").is_file());
    assert!(read_unburger(&install.join("build/install-manifest.json"))
        .installed
        .is_none());
    assert_eq!(
        read_language(&install.join("nxrt.ini")).as_deref(),
        Some("English")
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn interrupted_install_is_recovered_from_the_backup() {
    let root = temp_root("recover");
    let install = root.join("game");
    let payload_root = root.join("payload");
    let archive_dir = root.join("archives");
    fs::create_dir_all(&payload_root).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    write_nso_main(&install.join("exefs"), &bid);
    fs::write(install.join("nxrt.ini"), "[system]\nlanguage = auto\n").unwrap();

    let provider = UnburgerProvider::with_io(
        UnburgerPaths::new(&install, &payload_root),
        "python3",
        Box::new(launcher_unburger::http::UreqHttp),
        Box::new(QueueRunner::new(&[])),
        true,
    );
    let work = provider.paths().work.clone();
    fs::create_dir_all(provider.paths().staging.join("install-123")).unwrap();
    fs::create_dir_all(work.join("backup-123/romfs/ub")).unwrap();
    fs::write(work.join("backup-123/romfs/ub/a.bdat"), b"x").unwrap();

    assert!(provider.recover().unwrap());
    assert!(!provider.paths().staging.join("install-123").exists());
    assert!(install.join("mods/UNBURGER/romfs/ub/a.bdat").is_file());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn local_archive_selection_rejects_switch1() {
    // A synthetic Switch 1 layout: `romfs/bdat/jp` without the Switch 2 `romfs/ub` folder or IPS.
    // Building it here keeps the rejection contract hermetic instead of depending on a retail
    // archive; the real-archive structure is covered by the `external-archive` suite.
    let tmp = temp_root("local-select");
    let switch1 = tmp.join("switch1.zip");
    {
        use zip::write::SimpleFileOptions;
        let file = File::create(&switch1).unwrap();
        let mut z = zip::ZipWriter::new(file);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        z.add_directory("Xenoblade 2 Unburger/", opts).unwrap();
        z.start_file("Xenoblade 2 Unburger/romfs/bdat/jp/a_ms.bdat", opts)
            .unwrap();
        z.write_all(b"BDAT").unwrap();
        z.finish().unwrap();
    }
    let provider = UnburgerProvider::with_io(
        UnburgerPaths::new(tmp.join("game"), tmp.join("payload")),
        "python3",
        Box::new(launcher_unburger::http::UreqHttp),
        Box::new(QueueRunner::new(&[])),
        true,
    );
    let bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    let err = provider
        .select(
            &TranslationChoice::LocalArchive(switch1),
            &CompatibilityContext::xc2_301(&bid),
        )
        .unwrap_err();
    assert!(err.contains("Switch 1") || err.contains("not a compatible Switch 2"));
    let _ = fs::remove_dir_all(&tmp);
}
