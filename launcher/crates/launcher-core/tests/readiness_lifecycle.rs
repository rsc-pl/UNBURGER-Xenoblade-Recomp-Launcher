// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-title Setup → Play discovery → readiness refresh lifecycle.
//!
//! A Play session grows the translated shader cache and the pipeline key file. That growth is
//! incremental maintenance: the runtime prepares the new entries on launch, and the next readiness
//! refresh must stay playable without asking for Setup again. Only a broken cache, a deleted
//! artifact or a changed runtime preparation identity may invalidate the preparation.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::game::GameKind;
use launcher_core::setup::archive_shaders::{
    native_shaders_ready, native_shaders_step_complete, shaders_pending,
};
use launcher_core::setup::prepare_signature::{
    prepare_paths, prepare_signature_path, prepare_state_path, write_failure, write_signature,
    PrepareReadiness,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-readiness-lifecycle-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn marker(key: &str, programs: u64, prepared: u64, missing: u64) -> String {
    format!(
        "key: {key}\nprograms: {programs}\nprepared: {prepared}\nmissing: {missing}\nfailed: 0\nseconds: 0.1\ncomplete: 1\n"
    )
}

fn key(programs: u64, keyrecords: u64, gpu: &str) -> String {
    format!(
        "scheme=4 programs={programs} rasters=2 keys=0123456789abcdef keyrecords={keyrecords} gpu={gpu} driver=1 api=2 cache=abc salt="
    )
}

struct Fixture {
    root: TempDir,
    game: GameKind,
    exe: PathBuf,
    keys: PathBuf,
    programs: PathBuf,
}

impl Fixture {
    fn install(game: GameKind) -> Self {
        let root = TempDir::new(game.profile().label);
        let exe = root.0.join(game.profile().executable);
        write(&exe, b"\x7fELFfixture");
        let cache = root.0.join("shader_cache/spirv");
        write(&cache.join("base.spv"), b"spv");
        write(
            &cache.join("results.tsv"),
            b"hash\tgroup\tstage\nbase\t.\tvertex\n",
        );
        write(&root.0.join("build/prefilled"), b"fixture\n");
        write(&root.0.join("nxrt.ini"), b"[nvn]\nprepare_cache = 1\n");

        let (keys, pipeline_cache) = prepare_paths(game, &root.0);
        write(&keys, b"NXPKEYS2fixture-records");
        write(&pipeline_cache, b"cache");
        let programs = root.0.join("shader_cache/programs.bin");
        if game != GameKind::Xc1 {
            write(&programs, b"MPRPRG01\x00\x00\x00\x00\x00\x00\x00\x00");
        }
        let baseline = marker(&key(2, 7, "GPU"), 2, 2, 0);
        write(&prepare_state_path(&root.0), baseline.as_bytes());
        write_signature(game, &root.0, &exe).unwrap();
        Self {
            root,
            game,
            exe,
            keys,
            programs,
        }
    }

    fn root(&self) -> &Path {
        &self.root.0
    }

    fn ready(&self) -> PrepareReadiness {
        native_shaders_ready(self.game, self.root())
    }

    /// A Play session translated one more shader and appended its pipeline keys/program record.
    fn grow_after_play(&self) {
        write(
            &self.root().join("shader_cache/spirv/grown.spv"),
            b"spv-grown",
        );
        let results = self.root().join("shader_cache/spirv/results.tsv");
        let mut text = fs::read_to_string(&results).unwrap();
        text.push_str("grown\t.\tfragment\n");
        write(&results, text);
        let mut keys = fs::read(&self.keys).unwrap();
        keys.extend_from_slice(b"-grown");
        write(&self.keys, keys);
        if self.programs.is_file() {
            let mut programs = fs::read(&self.programs).unwrap();
            programs.extend_from_slice(b"-grown");
            write(&self.programs, programs);
        }
        write(
            &prepare_state_path(self.root()),
            marker(&key(3, 9, "GPU"), 3, 3, 0),
        );
    }

    /// A completed optional preparation with no pipelines built, on the same device.
    fn empty_optional_preparation(&self) {
        let state = if self.game == GameKind::Xc1 {
            // Scheme 5 with the whole-only and compute sets the XB1 runtime records.
            "key: scheme=5 programs=991 rasters=2 keys=fad18533955d0df0 keyrecords=1220 whole=107 compute=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
             programs: 991\nprepared: 0\nmissing: 991\nfailed: 0\nseconds: 0.01\ncomplete: 1\n\
             whole: 107\nwhole_prepared: 0\nwhole_missing: 107\nwhole_failed: 0\n\
             compute: 1\ncompute_prepared: 0\ncompute_missing: 1\ncompute_failed: 0\n"
                .to_string()
        } else {
            marker(&key(991, 1220, "GPU"), 991, 0, 991)
        };
        let _ = fs::remove_file(prepare_signature_path(self.root()));
        write(&prepare_state_path(self.root()), state.as_bytes());
    }

    fn corrupt_cache(&self) {
        fs::remove_file(self.root().join("shader_cache/spirv/base.spv")).unwrap();
        fs::remove_file(self.root().join("shader_cache/spirv/grown.spv")).unwrap();
    }

    fn device_change(&self) {
        write(
            &prepare_state_path(self.root()),
            marker(&key(3, 9, "OTHER-GPU"), 3, 3, 0),
        );
    }
}

fn lifecycle(game: GameKind) {
    let fixture = Fixture::install(game);
    assert!(
        fixture.ready().is_ready(),
        "{game:?} baseline: {:?}",
        fixture.ready()
    );

    // Play discovers shaders and appends keys. The next refresh is maintenance, not Setup.
    fixture.grow_after_play();
    let growth = fixture.ready();
    assert!(growth.playable(), "{game:?} growth: {growth:?}");
    assert!(!growth.is_ready(), "{game:?} growth must not claim Ready");
    assert!(
        matches!(growth, PrepareReadiness::Maintenance(_)),
        "{game:?} growth: {growth:?}"
    );
    assert!(
        native_shaders_step_complete(game, fixture.root()),
        "{game:?} growth must not re-run the shaders step"
    );
    assert!(!shaders_pending(fixture.root(), game), "{game:?}");

    // An empty optional preparation remains playable with prewarm pending.
    fixture.empty_optional_preparation();
    let empty = fixture.ready();
    assert!(empty.playable(), "{game:?} empty: {empty:?}");
    assert!(!empty.is_ready(), "{game:?} empty must not claim Ready");
    assert!(
        matches!(empty, PrepareReadiness::PrecompilePending(_)),
        "{game:?} empty: {empty:?}"
    );
    assert!(
        native_shaders_step_complete(game, fixture.root()),
        "{game:?} empty preparation must not re-run the shaders step"
    );

    // A failed optional attempt recorded before Play grew the inputs still describes the same
    // installation: growth must not turn it into a blocker.
    let _ = fs::remove_file(prepare_signature_path(fixture.root()));
    write(
        &prepare_state_path(fixture.root()),
        marker(&key(2, 7, "GPU"), 2, 2, 0)
            .replace("complete: 1", "complete: 0")
            .as_bytes(),
    );
    write_failure(
        game,
        fixture.root(),
        &fixture.exe,
        "the optional preparation crashed",
    )
    .unwrap();
    fixture.grow_after_play();
    let failed_growth = fixture.ready();
    assert!(
        matches!(&failed_growth, PrepareReadiness::PrecompilePending(detail) if detail.contains("crashed")),
        "{game:?} failed growth: {failed_growth:?}"
    );
    assert!(failed_growth.playable());

    // A genuinely missing translation is still incomplete.
    fixture.corrupt_cache();
    assert!(!fixture.ready().playable(), "{game:?} missing cache");
    assert!(
        !native_shaders_step_complete(game, fixture.root()),
        "{game:?} missing cache must re-run the shaders step"
    );

    // Restore a complete cache and a current signature, then prove a device change still blocks.
    write(&fixture.root().join("shader_cache/spirv/base.spv"), b"spv");
    write(
        &fixture.root().join("shader_cache/spirv/results.tsv"),
        b"hash\tgroup\tstage\nbase\t.\tvertex\n",
    );
    write(
        &prepare_state_path(fixture.root()),
        marker(&key(3, 9, "GPU"), 3, 3, 0).as_bytes(),
    );
    write_signature(game, fixture.root(), &fixture.exe).unwrap();
    assert!(fixture.ready().is_ready(), "{game:?} restored");
    fixture.device_change();
    let changed = fixture.ready();
    assert!(
        matches!(changed, PrepareReadiness::Stale(_)),
        "{game:?} device change: {changed:?}"
    );
    assert!(
        !changed.playable(),
        "{game:?} device change must block Play"
    );
    assert!(!native_shaders_step_complete(game, fixture.root()));
}

#[test]
fn xb1_setup_play_discovery_exit_readiness_refresh_play_again() {
    lifecycle(GameKind::Xc1);
}

#[test]
fn xb2_setup_play_discovery_exit_readiness_refresh_play_again() {
    lifecycle(GameKind::Xc2);
}

#[test]
fn xb3_setup_play_discovery_exit_readiness_refresh_play_again() {
    lifecycle(GameKind::Xc3);
}

#[test]
fn xcx_setup_play_discovery_exit_readiness_refresh_play_again() {
    lifecycle(GameKind::Xcx);
}
