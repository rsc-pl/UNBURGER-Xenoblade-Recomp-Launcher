// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end voice manager checks. Every fixture is a tiny synthetic JSON document; no real
//! pack is read and every temporary directory is created below the platform temp directory.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use zip::write::SimpleFileOptions;

use super::manager::{VoiceDensity, VoiceManager, VoicePaths};
use super::{VoiceError, VoiceLayout};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "xc2-voice-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn manager(root: &Path) -> VoiceManager {
    VoiceManager::new(VoicePaths {
        root: root.join("voice_subtitles"),
        config: root.join("nxrt.ini"),
    })
}

fn valid_pack() -> String {
    r#"{
        "meta": {"display_name": "Test Pack", "language": "en", "pack_version": "1.0"},
        "speakers": {"1": {"name": "Rex", "role": "driver", "partner_id": 11}},
        "cues": {
            "voice_01010101_Play": {"speaker_id": 1, "priority": 1, "tag": "Break",
                                    "duration_sec": 1.25, "text_full": "Line one",
                                    "text_compact": "L1"},
            "voice_01010102_Play": {"speaker_id": 1, "text_full": "Line two"}
        }
    }"#
    .to_string()
}

fn simple_pack(text: &str) -> String {
    format!(r#"{{"cues":{{"voice_01010101_Play":{{"speaker_id":1,"text_full":{text:?}}}}}}}"#)
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).unwrap();
    let mut archive = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        archive.start_file(*name, options).unwrap();
        archive.write_all(data).unwrap();
    }
    archive.finish().unwrap();
}

#[test]
fn import_json_installs_and_reports_metadata() {
    let dir = temp_dir("import-json");
    let source = dir.join("My Pack.JSON");
    write(&source, &valid_pack());
    let manager = manager(&dir);
    let result = manager.import_json(&source, false).unwrap();

    assert_eq!(result.outcome.stems(), vec!["mypack"]);
    assert!(result.outcome.replaced.is_empty());
    assert_eq!(result.outcome.files, 1);
    assert!(dir.join("voice_subtitles/mypack.json").is_file());

    let status = result.status;
    assert_eq!(status.installed_count(), 1);
    let pack = &status.packs[0];
    assert_eq!(pack.stem, "mypack");
    assert_eq!(pack.label(), "Test Pack");
    assert_eq!(pack.language.as_deref(), Some("en"));
    assert_eq!(pack.pack_version.as_deref(), Some("1.0"));
    assert_eq!(pack.format_version, Some(1));
    assert_eq!(pack.cues, 2);
    assert_eq!(pack.speakers, 1);
    assert!(pack.valid);
}

#[test]
fn import_json_rejects_invalid_json() {
    let dir = temp_dir("bad-json");
    let source = dir.join("broken.json");
    write(&source, "{not json");
    let error = manager(&dir).import_json(&source, false).unwrap_err();
    assert!(matches!(error, VoiceError::InvalidJson { .. }), "{error}");
    assert!(!dir.join("voice_subtitles/broken.json").exists());
}

#[test]
fn import_json_rejects_missing_or_empty_cues() {
    let dir = temp_dir("cues");
    let manager = manager(&dir);
    for (name, body) in [
        ("missing.json", r#"{"speakers": {}}"#),
        ("empty.json", r#"{"cues": {}}"#),
    ] {
        let source = dir.join(name);
        write(&source, body);
        let error = manager.import_json(&source, false).unwrap_err();
        assert!(
            matches!(
                error,
                VoiceError::MissingField { .. } | VoiceError::InvalidField { .. }
            ),
            "{error}"
        );
        assert!(!dir.join("voice_subtitles").join(name).exists());
    }
}

#[test]
fn import_json_rejects_incompatible_schema() {
    let dir = temp_dir("schema");
    let source = dir.join("future.json");
    write(
        &source,
        r#"{"format_version": 2, "cues": {"voice_1_Play": {"speaker_id": 1, "text_full": "x"}}}"#,
    );
    let error = manager(&dir).import_json(&source, false).unwrap_err();
    assert!(matches!(
        error,
        VoiceError::UnsupportedVersion {
            found: 2,
            supported: 1,
            ..
        }
    ));
    assert!(!dir.join("voice_subtitles/future.json").exists());
}

#[test]
fn import_json_rejects_missing_required_cue_fields() {
    let dir = temp_dir("cue-fields");
    let manager = manager(&dir);
    for (name, body) in [
        (
            "speaker.json",
            r#"{"cues": {"voice_1_Play": {"text_full": "x"}}}"#,
        ),
        (
            "text.json",
            r#"{"cues": {"voice_1_Play": {"speaker_id": 1}}}"#,
        ),
        (
            "priority.json",
            r#"{"cues": {"voice_1_Play": {"speaker_id": 1, "priority": 9, "text_full": "x"}}}"#,
        ),
    ] {
        let source = dir.join(name);
        write(&source, body);
        let error = manager.import_json(&source, false).unwrap_err();
        assert!(
            matches!(
                error,
                VoiceError::MissingField { .. } | VoiceError::InvalidField { .. }
            ),
            "{error}"
        );
    }
}

#[test]
fn string_format_version_with_a_minor_part_is_accepted() {
    let dir = temp_dir("schema-string");
    let source = dir.join("v1.json");
    write(
        &source,
        r#"{"format_version": "1.0", "cues": {"voice_1_Play": {"speaker_id": 1, "text_full": "x"}}}"#,
    );
    let status = manager(&dir).import_json(&source, false).unwrap().status;
    assert_eq!(status.packs[0].format_version, Some(1));
}

#[test]
fn import_zip_accepts_root_and_voice_subtitles_layout_and_readme() {
    let dir = temp_dir("zip-layout");
    let archive = dir.join("packs.zip");
    write_zip(
        &archive,
        &[
            ("one.json", simple_pack("one").as_bytes()),
            ("voice_subtitles/two.json", simple_pack("two").as_bytes()),
            ("voice_subtitles/README.md", b"readme"),
            ("notes.txt", b"ignored"),
        ],
    );
    let result = manager(&dir).import_zip(&archive, false).unwrap();
    assert_eq!(result.outcome.stems(), vec!["one", "two"]);
    assert!(result.outcome.readme);
    assert!(dir.join("voice_subtitles/one.json").is_file());
    assert!(dir.join("voice_subtitles/two.json").is_file());
    assert!(!dir.join("voice_subtitles/README.md").exists());
    assert!(!dir.join("voice_subtitles/notes.txt").exists());
}

#[test]
fn zip_import_is_all_or_nothing_when_one_member_is_invalid() {
    let dir = temp_dir("zip-partial");
    let archive = dir.join("packs.zip");
    write_zip(
        &archive,
        &[
            ("good.json", simple_pack("good").as_bytes()),
            ("bad.json", b"{broken"),
        ],
    );
    let error = manager(&dir).import_zip(&archive, false).unwrap_err();
    assert!(matches!(error, VoiceError::InvalidJson { .. }), "{error}");
    assert!(!dir.join("voice_subtitles/good.json").exists());
    assert!(!dir.join("voice_subtitles/bad.json").exists());
}

#[test]
fn zip_import_rejects_traversal_and_backslashes() {
    let dir = temp_dir("zip-traversal");
    for (name, entry) in [
        ("traversal.zip", "../escape.json"),
        ("backslash.zip", "voice_subtitles\\escape.json"),
    ] {
        let archive = dir.join(name);
        write_zip(&archive, &[(entry, simple_pack("x").as_bytes())]);
        let error = manager(&dir).import_zip(&archive, false).unwrap_err();
        assert!(matches!(error, VoiceError::UnsafePath(_)), "{error}");
    }
}

#[test]
fn zip_import_rejects_a_duplicate_stem() {
    let dir = temp_dir("zip-duplicate");
    let archive = dir.join("dup.zip");
    write_zip(
        &archive,
        &[
            ("a.json", simple_pack("root").as_bytes()),
            ("voice_subtitles/a.json", simple_pack("sub").as_bytes()),
        ],
    );
    let error = manager(&dir).import_zip(&archive, false).unwrap_err();
    assert!(
        matches!(error, VoiceError::Duplicate(ref stem) if stem == "a"),
        "{error}"
    );
    assert!(!dir.join("voice_subtitles/a.json").exists());
}

#[test]
fn zip_import_rejects_a_readme_only_archive() {
    let dir = temp_dir("zip-readme");
    let archive = dir.join("readme.zip");
    write_zip(&archive, &[("README.txt", b"nothing here")]);
    let error = manager(&dir).import_zip(&archive, false).unwrap_err();
    assert!(matches!(error, VoiceError::Empty(_)), "{error}");
}

#[test]
fn duplicate_stem_requires_replace_and_reports_the_conflict() {
    let dir = temp_dir("conflict");
    let manager = manager(&dir);
    let source = dir.join("en.json");
    write(&source, &simple_pack("old"));
    manager.import_json(&source, false).unwrap();

    write(&source, &simple_pack("new"));
    let error = manager.import_json(&source, false).unwrap_err();
    assert!(
        matches!(error, VoiceError::Conflict(ref stems) if stems == &vec!["en".to_string()]),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("voice_subtitles/en.json")).unwrap(),
        simple_pack("old")
    );

    let result = manager.import_json(&source, true).unwrap();
    assert_eq!(result.outcome.replaced, vec!["en".to_string()]);
    assert_eq!(
        fs::read_to_string(dir.join("voice_subtitles/en.json")).unwrap(),
        simple_pack("new")
    );
    assert!(!dir.join("voice_subtitles/.en.json.xc2-backup").exists());
}

#[test]
fn a_failed_replacement_keeps_the_previous_pack() {
    let dir = temp_dir("replace-fail");
    let manager = manager(&dir);
    let source = dir.join("en.json");
    write(&source, &simple_pack("old"));
    manager.import_json(&source, false).unwrap();

    write(&source, "{broken");
    assert!(manager.import_json(&source, true).is_err());
    assert_eq!(
        fs::read_to_string(dir.join("voice_subtitles/en.json")).unwrap(),
        simple_pack("old")
    );
    assert!(!dir.join("voice_subtitles/.en.json.xc2-backup").exists());
}

#[test]
fn delete_is_scoped_to_one_pack_json() {
    let dir = temp_dir("delete-scope");
    let manager = manager(&dir);
    let root = dir.join("voice_subtitles");
    write(&root.join("en.json"), &simple_pack("en"));
    write(&root.join("README.md"), "keep");
    write(&root.join("nested/other.json"), &simple_pack("other"));

    for invalid in ["../nxrt.ini", "nested/other", "en.json", "..", ""] {
        assert!(manager.delete(invalid).is_err(), "{invalid}");
    }
    assert!(root.join("nested/other.json").is_file());

    let result = manager.delete("en").unwrap();
    assert_eq!(result.deleted, "en");
    assert!(!root.join("en.json").exists());
    assert_eq!(fs::read_to_string(root.join("README.md")).unwrap(), "keep");
    assert!(root.join("nested/other.json").is_file());
}

#[cfg(unix)]
#[test]
fn delete_refuses_a_symlink() {
    let dir = temp_dir("delete-symlink");
    let root = dir.join("voice_subtitles");
    fs::create_dir_all(&root).unwrap();
    let outside = dir.join("outside.json");
    write(&outside, &simple_pack("outside"));
    std::os::unix::fs::symlink(&outside, root.join("link.json")).unwrap();
    let error = manager(&dir).delete("link").unwrap_err();
    assert!(matches!(error, VoiceError::UnsafeTarget(_)), "{error}");
    assert!(outside.is_file());
}

#[test]
fn voice_lang_aliases_are_normalized() {
    let dir = temp_dir("aliases");
    let manager = manager(&dir);
    assert_eq!(
        manager.set_language("zh-cn").unwrap().active_language,
        "zh_hans"
    );
    assert_eq!(
        manager.set_language("zh_tw").unwrap().active_language,
        "zh_hant"
    );
    assert_eq!(manager.set_language("jp").unwrap().active_language, "ja");
    assert_eq!(
        manager.set_language("en_unburger").unwrap().active_language,
        "en_unburger"
    );
    assert!(manager.set_language("not a code!").is_ok());
    assert_eq!(manager.settings().language, "zh_hans");
}

#[test]
fn activate_requires_an_installed_pack_and_writes_voice_lang() {
    let dir = temp_dir("activate");
    let manager = manager(&dir);
    let source = dir.join("unburger_en.json");
    write(&source, &simple_pack("line"));
    manager.import_json(&source, false).unwrap();

    let status = manager.activate("unburger_en").unwrap();
    assert_eq!(status.active_language, "unburger_en");
    assert!(status.active_pack().is_some());
    assert!(matches!(
        manager.activate("missing").unwrap_err(),
        VoiceError::NotFound(_)
    ));
}

#[test]
fn activating_an_invalid_pack_is_refused() {
    let dir = temp_dir("activate-invalid");
    let manager = manager(&dir);
    write(&dir.join("voice_subtitles/broken.json"), "{broken");
    let error = manager.activate("broken").unwrap_err();
    assert!(matches!(error, VoiceError::InvalidField { .. }), "{error}");
}

#[test]
fn density_and_subtitles_toggle_persist() {
    let dir = temp_dir("settings");
    let manager = manager(&dir);
    manager.set_density(VoiceDensity::Balanced).unwrap();
    manager.set_subtitles(false).unwrap();

    let reloaded = manager.settings();
    assert_eq!(reloaded.density, VoiceDensity::Balanced);
    assert!(!reloaded.subtitles);
    let text = fs::read_to_string(dir.join("nxrt.ini")).unwrap();
    assert!(text.contains("voice_density"));
    assert!(text.contains("balanced"));
    assert!(text.contains("voice_subtitles"));
}

#[test]
fn settings_preserve_unknown_lines_and_other_sections() {
    let dir = temp_dir("preserve-ini");
    let manager = manager(&dir);
    write(
        &dir.join("nxrt.ini"),
        "[system]\nlanguage = Japanese\n\n[xc2]\n# keep this comment\nvoice_max_lines = 4\nvoice_lang = zh_cn\n\n[gfx]\nresolution = 1920x1080\n",
    );
    manager.set_density(VoiceDensity::Minimal).unwrap();
    manager.set_language("jp").unwrap();
    let text = fs::read_to_string(dir.join("nxrt.ini")).unwrap();
    assert!(text.contains("language = Japanese"), "{text}");
    assert!(text.contains("# keep this comment"), "{text}");
    assert!(text.contains("voice_max_lines = 4"), "{text}");
    assert!(text.contains("resolution = 1920x1080"), "{text}");
    assert!(text.contains("minimal"), "{text}");
    assert!(text.contains("voice_lang = ja"), "{text}");
}

#[test]
fn imports_and_deletes_preserve_saves_and_mods() {
    let dir = temp_dir("preserve-data");
    let manager = manager(&dir);
    write(&dir.join("save/slot1.sav"), "save");
    write(&dir.join("mods/Better UI/mod.json"), "{}");
    write(&dir.join("mods/Better UI/romfs/a.bin"), "rom");

    let source = dir.join("en.json");
    write(&source, &simple_pack("line"));
    manager.import_json(&source, false).unwrap();
    manager.set_language("en").unwrap();
    manager.delete("en").unwrap();

    assert_eq!(
        fs::read_to_string(dir.join("save/slot1.sav")).unwrap(),
        "save"
    );
    assert_eq!(
        fs::read_to_string(dir.join("mods/Better UI/mod.json")).unwrap(),
        "{}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("mods/Better UI/romfs/a.bin")).unwrap(),
        "rom"
    );
}

#[test]
fn list_reports_metadata_and_keeps_invalid_packs_visible() {
    let dir = temp_dir("list-metadata");
    let manager = manager(&dir);
    let root = dir.join("voice_subtitles");
    write(&root.join("good.json"), &valid_pack());
    write(&root.join("broken.json"), "{broken");
    write(&root.join("readme.txt"), "ignored");

    let status = manager.status();
    assert_eq!(status.installed_count(), 2);
    assert_eq!(status.invalid_count(), 1);
    let good = status
        .packs
        .iter()
        .find(|pack| pack.stem == "good")
        .unwrap();
    assert_eq!(good.cues, 2);
    assert_eq!(good.speakers, 1);
    assert_eq!(good.label(), "Test Pack");
    let broken = status
        .packs
        .iter()
        .find(|pack| pack.stem == "broken")
        .unwrap();
    assert!(!broken.valid);
    assert!(broken.error.is_some());
}

#[test]
fn list_uses_the_stem_when_a_pack_has_no_display_name() {
    let dir = temp_dir("list-fallback");
    let manager = manager(&dir);
    write(
        &dir.join("voice_subtitles/plain.json"),
        &simple_pack("no meta"),
    );
    let status = manager.status();
    assert_eq!(status.packs[0].label(), "plain");
}

#[test]
fn import_path_rejects_unsupported_extensions() {
    let dir = temp_dir("unsupported");
    let source = dir.join("pack.7z");
    write(&source, "not a pack");
    let error = manager(&dir).import_path(&source, false).unwrap_err();
    assert!(matches!(error, VoiceError::UnsupportedType(_)), "{error}");
}

#[test]
fn status_of_a_missing_directory_is_empty() {
    let dir = temp_dir("missing");
    let status = manager(&dir).status();
    assert!(status.packs.is_empty());
    assert_eq!(status.active_language, "zh_hans");
    assert!(status.settings.subtitles);
}

#[test]
fn deleting_the_active_pack_removes_only_the_file() {
    let dir = temp_dir("delete-active");
    let manager = manager(&dir);
    let root = dir.join("voice_subtitles");
    write(&root.join("en.json"), &simple_pack("line"));
    manager.set_language("en").unwrap();
    let result = manager.delete("en").unwrap();
    assert!(result.status.packs.is_empty());
    assert_eq!(result.status.active_language, "en");
    assert!(!root.join("en.json").exists());
}

#[test]
fn pack_path_stays_inside_the_voice_directory() {
    let layout = VoiceLayout {
        root: PathBuf::from("/game/voice_subtitles"),
    };
    assert_eq!(
        layout.pack("en"),
        PathBuf::from("/game/voice_subtitles/en.json")
    );
    assert!(!VoiceLayout::valid_language_code("../nxrt.ini"));
}
