// SPDX-License-Identifier: GPL-3.0-or-later
//! Live voice-subtitle pack probe.
//!
//! `#[ignore]`d: imports a real Switch 2 voice ZIP into a
//! throw-away install root. No socket is opened.
//!
//! ```text
//! XC2_VOICE_ZIP=.../Xenoblade-2-Voice-Subtitles-Unburger-Switch2-0-9-4-.zip \
//! XC2_VOICE_ROOT=<prepared voice install> \
//! cargo test -p launcher-core --offline --test real_voice -- --ignored --nocapture
//! ```

use std::fs;
use std::path::PathBuf;

use launcher_core::voice::manager::{VoiceDensity, VoiceManager};
use launcher_core::voice::validate::validate_pack_file;

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

#[test]
#[ignore = "live voice-pack import probe; requires the real Switch 2 voice ZIP via XC2_VOICE_ZIP"]
fn switch2_voice_pack_validates_imports_activates_and_keeps_japanese_selectable() {
    let (zip, root) = (
        env_path("XC2_VOICE_ZIP").expect("set XC2_VOICE_ZIP to the real voice package ZIP"),
        env_path("XC2_VOICE_ROOT").expect("set XC2_VOICE_ROOT to a writable task directory"),
    );
    assert_eq!(fs::metadata(&zip).unwrap().len(), 387_869);

    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let manager = VoiceManager::for_install_root(&root);
    let result = manager
        .import_zip(&zip, false)
        .expect("import the real voice pack");

    // The archive holds exactly one pack plus a README that is not copied.
    assert_eq!(result.outcome.files, 1);
    assert_eq!(result.outcome.stems(), vec!["unburger_en"]);
    assert!(result.outcome.readme);
    let pack = &result.outcome.installed[0];
    assert_eq!(pack.metadata.cues, 19_026);
    assert_eq!(pack.metadata.speakers, 211);
    assert_eq!(pack.metadata.format_version, 1);
    assert!(root.join("voice_subtitles/unburger_en.json").is_file());
    assert!(!root.join("voice_subtitles/README.md").exists());

    // Validate the installed file directly too, not just the import path.
    let metadata =
        validate_pack_file(&root.join("voice_subtitles/unburger_en.json")).expect("revalidate");
    assert_eq!(metadata.cues, 19_026);
    assert_eq!(metadata.speakers, 211);

    // Status sees one valid active pack after activation.
    let status = manager.activate("unburger_en").expect("activate pack");
    assert_eq!(status.installed_count(), 1);
    assert_eq!(status.invalid_count(), 0);
    assert_eq!(status.active_language, "unburger_en");
    assert_eq!(status.active_pack().map(|pack| pack.cues), Some(19_026));
    assert_eq!(status.active_pack().map(|pack| pack.speakers), Some(211));

    // Subtitle toggle and density write through to nxrt.ini.
    let status = manager.set_subtitles(true).expect("enable subtitles");
    assert!(status.settings.subtitles);
    let status = manager
        .set_density(VoiceDensity::Balanced)
        .expect("set density");
    assert_eq!(status.settings.density, VoiceDensity::Balanced);

    // JP remains a selectable language, and switching back re-activates the pack.
    manager.set_language("jp").expect("select Japanese");
    let japanese = manager.status();
    assert_eq!(japanese.active_language, "ja");
    let restored = manager
        .activate("unburger_en")
        .expect("re-activate the English subtitle pack");
    assert_eq!(restored.active_language, "unburger_en");

    let ini = fs::read_to_string(root.join("nxrt.ini")).expect("nxrt.ini exists");
    assert!(ini.contains("voice_lang = unburger_en"));
    assert!(ini.contains("voice_subtitles = 1"));
    assert!(ini.contains("voice_density = balanced"));
}
