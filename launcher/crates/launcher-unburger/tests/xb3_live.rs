// SPDX-License-Identifier: GPL-3.0-or-later
//! Live XB3 UNBURGER provider run against the v0.5.0 reference archive.
//!
//! `#[ignore]`d because it reads the multi-megabyte official archive and a copy of the input
//! ExeFS from a disposable test install. The provider installs the mod and writes configuration
//! and patched ExeFS under the supplied test root. Do not point this test at a normal game
//! installation. It never opens a socket and writes only under the install root named by
//! `XB3_LIVE_INSTALL`.
//!
//! Required environment:
//!   XB3_LIVE_INSTALL  disposable test install root containing `exefs/main` (a copy of the input
//!                     ExeFS; the test writes under this root)
//!   XB3_LIVE_ZIP      `Xenoblade-3-Unburger-Switch2-0.5.0.zip`
//!   XB3_LIVE_PAYLOAD  launcher payload root that carries `tools/mods/exefs_patch.py`
//! Optional: XB3_LIVE_PYTHON (default `python3`).
//!
//! Run: `cargo test -p launcher-unburger --offline --test xb3_live -- --ignored --nocapture`

use std::path::PathBuf;

use launcher_unburger::mods_ini;
use launcher_unburger::xb3::{
    read_manifest, Xb3CompatibilityContext, Xb3Paths, Xb3Provider, RELEASE_050_BDAT_FILES,
    RELEASE_050_SHA256, TARGET_BUILD_ID_40,
};

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

#[test]
#[ignore = "live provider run; requires the pinned XB3 archive and a real ExeFS"]
fn live_v050_install_applies_ips_before_lift_and_records_the_manifest() {
    let (install, zip, payload) = (
        env_path("XB3_LIVE_INSTALL")
            .expect("set XB3_LIVE_INSTALL to an isolated test install root"),
        env_path("XB3_LIVE_ZIP").expect("set XB3_LIVE_ZIP to the pinned XB3 archive"),
        env_path("XB3_LIVE_PAYLOAD").expect("set XB3_LIVE_PAYLOAD to the provider payload"),
    );
    let python = env_path("XB3_LIVE_PYTHON").unwrap_or_else(|| PathBuf::from("python3"));

    let paths = Xb3Paths::new(&install);
    let provider = Xb3Provider::new(paths.clone(), python, &payload);
    let ctx = Xb3CompatibilityContext::new(TARGET_BUILD_ID_40);

    // 1. Selection: only the pinned Switch 2 asset is accepted, and the hash is re-checked.
    let selected = provider
        .select_local(&zip, &ctx)
        .expect("select the pinned v0.5.0 Switch 2 archive");
    assert_eq!(selected.validated.archive_sha256, RELEASE_050_SHA256);
    assert!(selected.validated.pinned_release_verified);
    assert!(selected.validated.structure.is_switch2_layout());
    assert_eq!(
        selected.validated.structure.romfs_bdat_ub_files,
        RELEASE_050_BDAT_FILES
    );
    assert!(selected.validated.structure.sortkey_present);
    assert_eq!(selected.validated.structure.ips.len(), 1);
    assert_eq!(selected.validated.structure.ips[0].info.records, 7);
    assert_eq!(selected.validated.structure.ips[0].info.bytes, 1099);

    // 2. Transactional install with the IPS applied to build/exefs-patched before any lift.
    let outcome = provider
        .install(&selected, true)
        .expect("install the Switch 2 archive and apply its IPS32");
    assert_eq!(outcome.installed.bdat_files, RELEASE_050_BDAT_FILES);
    assert!(outcome.installed.sortkey_present);
    assert!(outcome.installed.enabled);
    assert!(outcome.patch.active, "the IPS32 must be active");
    assert_eq!(outcome.patch.applied.len(), 1);
    assert_eq!(outcome.patch.applied[0].module, "main");
    assert_eq!(outcome.patch.applied[0].records, 7);

    // 3. On-disk evidence: 4200 BDAT (nested under evt/ game/ …) + sortkey + IPS in mods/,
    //    patched staging ExeFS, manifest.
    let ub = paths.mod_dir.join("romfs/bdat/ub");
    fn count_bdat(dir: &std::path::Path) -> usize {
        let mut total = 0;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += count_bdat(&path);
            } else if path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("bdat"))
            {
                total += 1;
            }
        }
        total
    }
    assert_eq!(count_bdat(&ub), RELEASE_050_BDAT_FILES);
    assert!(ub.join("sortkey.bin").is_file());
    assert!(paths
        .mod_dir
        .join("exefs/D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1.ips")
        .is_file());
    assert!(paths.patched_exefs.join("m3_state.json").is_file());
    assert!(paths.patched_exefs.join("main").is_file());
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(paths.patched_exefs.join("m3_state.json")).expect("m3_state.json"),
    )
    .expect("m3_state.json is JSON");
    assert_eq!(state["active"], true);
    assert_eq!(state["applied"][0]["records"], 7);

    // 4. Japanese language slot + [mods] order.
    assert_eq!(
        mods_ini::read_language(&paths.ini).as_deref(),
        Some("Japanese")
    );
    assert!(mods_ini::read_mods(&paths.ini).enabled("UNBURGER"));

    // 5. Launcher-owned manifest with archive/payload/RomFS hashes and the IPS record list.
    let manifest = read_manifest(&paths.manifest);
    let installed = manifest.installed.expect("installed record");
    assert_eq!(installed.archive_sha256, RELEASE_050_SHA256);
    assert_eq!(installed.archive_bytes, 4_294_633);
    assert_eq!(installed.ips.len(), 1);
    assert_eq!(installed.ips[0].records, 7);
    assert_eq!(
        installed.target_build_id,
        TARGET_BUILD_ID_40.to_ascii_lowercase()
    );
    assert_eq!(installed.required_language, "Japanese");
    assert_eq!(installed.payload_sha256.len(), 64);
    assert_eq!(installed.romfs_sha256.len(), 64);

    // 6. The patched main differs from the vanilla main and keeps the NSO0 header. The upstream
    //    patcher always re-emits an uncompressed NSO0, and the IPS32 needs the text/rodata
    //    padding, so `main` grows instead of keeping the vanilla size.
    let vanilla = std::fs::read(paths.exefs_source().join("main")).expect("vanilla main");
    let patched = std::fs::read(paths.patched_exefs.join("main")).expect("patched main");
    assert_eq!(&vanilla[..4], b"NSO0");
    assert_eq!(&patched[..4], b"NSO0");
    assert!(
        patched.len() >= vanilla.len(),
        "the widened staging copy can only grow"
    );
    assert_ne!(vanilla, patched, "the IPS32 must change main");

    // 6b. The five call sites now branch to the two injected caves, and the caves sit inside the
    //     text segment (this is what the padding widening buys).
    let header =
        launcher_unburger::xb3_nso::NsoHeader::parse(&patched).expect("patched main is NSO0");
    assert!(
        header.segments[0].dsize >= 0x1494ba0,
        "text must cover both IPS32 caves, got 0x{:x}",
        header.segments[0].dsize
    );
    assert_eq!(
        header.segments[1].mem_off, 0x1495000,
        "rodata must not move"
    );
    let text = header
        .segment_image(&patched, 0)
        .expect("text decodes and matches its SHA-256");
    // Vanilla `add x1, x21, #0x94` at 0x144c7c0 is replaced by `b #0x1494790`.
    assert_eq!(&text[0x144c7c0..0x144c7c4], &[0xf4, 0x1f, 0x01, 0x14]);
    // Cave A starts with the callee-save the patcher injected.
    assert_eq!(
        &text[0x1494790..0x1494798],
        &[0xe9, 0x2b, 0xbd, 0xa9, 0xeb, 0x33, 0x01, 0xa9]
    );

    // 7. The provider never writes the vanilla ExeFS.
    let vanilla_after = std::fs::read(paths.exefs_source().join("main")).expect("vanilla main");
    assert_eq!(vanilla, vanilla_after);

    eprintln!(
        "live UNBURGER OK: {} bdat, {} ips records, patch active={}, patched sha256={:?}",
        installed.bdat_files,
        installed.ips[0].records,
        outcome.patch.active,
        outcome.installed.payload_sha256
    );
}
