// SPDX-License-Identifier: GPL-3.0-or-later
//! Live UNBURGER release-archive probe against the downloaded official archives.
//!
//! `#[ignore]`d because it reads multi-megabyte official release assets. It never opens a
//! socket and never writes outside its own temporary extraction directory.

use std::path::PathBuf;

use launcher_unburger::archive::{extract_archive, extract_voice_pack, inspect_archive};
use launcher_unburger::ips::build_id_matches;
use launcher_unburger::profile::TARGET_BUILD_ID_40;

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

#[test]
#[ignore = "live archive probe; requires the official UNBURGER ZIPs"]
fn real_switch2_release_structure_matches_the_pinned_switch2_layout() {
    let zip = env_path("XC2_UNBURGER_ZIP")
        .expect("set XC2_UNBURGER_ZIP to the official Switch 2 UNBURGER archive");
    assert_eq!(std::fs::metadata(&zip).unwrap().len(), 3_945_406);
    let validated = inspect_archive(&zip, None).expect("inspect the real Switch 2 archive");

    assert_eq!(
        validated.archive_sha256,
        "e5cebbba750689f6c575f532761ed12017d863a34fc83f91359156fb5ac2ffbc"
    );
    assert!(validated.compatible());
    assert!(validated.structure.is_switch2_layout());
    assert_eq!(validated.structure.romfs_ub_files, 4_565);
    assert_eq!(validated.structure.romfs_bdat_jp_files, 0);
    assert!(validated.structure.additional_files.is_empty());
    assert!(validated.structure.executable_entries.is_empty());
    assert_eq!(validated.structure.ips.len(), 1);

    let ips = &validated.structure.ips[0];
    assert_eq!(
        ips.file_name,
        "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips"
    );
    assert_eq!(ips.info.records, 64);
    assert_eq!(ips.info.bytes, 785);
    assert_eq!(ips.info.build_id.to_ascii_uppercase(), TARGET_BUILD_ID_40);
    // The audited dump's 40-hex main ID is a prefix of the 64-hex NSO build ID.
    let module_bid = format!("{TARGET_BUILD_ID_40}aabbccddeeff001122334455");
    assert!(build_id_matches(&ips.info.build_id, &module_bid));

    let out = std::env::temp_dir().join(format!("unburger-extract-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let structure = extract_archive(&zip, &out).expect("extract the real archive");
    assert_eq!(structure.romfs_ub_files, 4_565);
    assert!(out.join("romfs/ub").is_dir());
    assert!(out
        .join("exefs/8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips")
        .is_file());
    assert!(out.join("romfs/ub/tlk7000004302_ms.bdat").is_file());
    assert!(!out.join("Xenoblade 2 Unburger SW2").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
#[ignore = "live archive probe; requires the official Switch 2 voice ZIP"]
fn real_voice_release_contains_exactly_one_validatable_subtitle_pack() {
    let zip = env_path("XC2_VOICE_ZIP").expect("set XC2_VOICE_ZIP to the real voice package ZIP");
    assert_eq!(std::fs::metadata(&zip).unwrap().len(), 387_869);
    assert_eq!(
        launcher_unburger::archive::file_sha256(&zip).unwrap(),
        "f03e88fd3069e60e747540dcd5cf780dfe2b0dd039e29701545355b5b893af67"
    );

    let out = std::env::temp_dir().join(format!("voice-extract-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let files = extract_voice_pack(&zip, &out).expect("extract the real voice pack");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "unburger_en.json");

    let metadata =
        launcher_core::voice::validate::validate_pack_file(&out.join("unburger_en.json"))
            .expect("the extracted pack validates");
    assert_eq!(metadata.cues, 19_026);
    assert_eq!(metadata.speakers, 211);
    let _ = std::fs::remove_dir_all(&out);
}
