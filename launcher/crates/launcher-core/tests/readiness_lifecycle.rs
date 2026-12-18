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
    shaders_pending_with_layout,
};
use launcher_core::setup::prepare_signature::{
    prepare_paths, prepare_signature_path, prepare_state_path, write_failure,
    write_failure_with_layout, write_signature, write_signature_with_layout, PrepareLayout,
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

fn write_profile_archive(root: &Path, game: GameKind) {
    write(&root.join("romfs/.keep"), b"");
    if let Some(archive) = game.profile().romfs_archive {
        write(&root.join("romfs").join(archive), b"archive");
    }
    if game == GameKind::Xc3 {
        let layout =
            launcher_core::setup::archive_shaders::ArchiveShaderLayout::resolve_for(game, root)
                .unwrap();
        let sources =
            launcher_core::setup::shader_census::sources_for_base_archive(&layout.archive);
        launcher_core::setup::shader_census::ensure_census_sources(
            &sources,
            &layout.work.join("census"),
        )
        .unwrap();
    }
}

impl Fixture {
    fn install(game: GameKind) -> Self {
        let root = TempDir::new(game.profile().label);
        write_profile_archive(&root.0, game);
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

/// The native Windows install: `<title>_boot.exe` and a Play working directory at the install
/// root, so the runtime writes `pipeline_keys.bin` beside the install root rather than under
/// `work/native`.
struct WindowsFixture {
    root: TempDir,
    game: GameKind,
    exe: PathBuf,
    keys: PathBuf,
    programs: PathBuf,
    shader: launcher_core::setup::archive_shaders::ArchiveShaderLayout,
    prepare: PrepareLayout,
}

impl WindowsFixture {
    fn install(game: GameKind) -> Self {
        let root = TempDir::new(&format!("{}-windows", game.profile().label));
        write_profile_archive(&root.0, game);
        let exe = root.0.join(format!("{}.exe", game.profile().executable));
        write(&exe, b"MZfixture");
        let cache = root.0.join("shader_cache/spirv");
        write(&cache.join("base.spv"), b"spv");
        write(
            &cache.join("results.tsv"),
            b"hash\tgroup\tstage\nbase\t.\tvertex\n",
        );
        write(&root.0.join("build/prefilled"), b"fixture\n");
        write(&root.0.join("nxrt.ini"), b"[nvn]\nprepare_cache = 1\n");
        write(&root.0.join("pipeline_cache.bin"), b"cache");
        let programs = root.0.join("shader_cache/programs.bin");
        if game != GameKind::Xc1 {
            write(&programs, b"MPRPRG01\x00\x00\x00\x00\x00\x00\x00\x00");
        }
        let baseline = marker(&key(2, 7, "GPU"), 2, 2, 0);
        write(&prepare_state_path(&root.0), baseline.as_bytes());
        let keys = root.0.join("pipeline_keys.bin");
        let shader = launcher_core::setup::native_windows::shader_layout(&root.0, game).unwrap();
        let prepare = launcher_core::setup::native_windows::prepare_layout(&root.0, game);
        write_signature_with_layout(game, &root.0, &exe, &prepare).unwrap();
        Self {
            root,
            game,
            exe,
            keys,
            programs,
            shader,
            prepare,
        }
    }

    fn root(&self) -> &Path {
        &self.root.0
    }

    fn ready(&self) -> PrepareReadiness {
        launcher_core::setup::native_windows::shader_readiness(self.root(), self.game)
    }

    fn step_complete(&self) -> bool {
        launcher_core::setup::native_windows::shaders_complete(self.root(), self.game)
    }

    /// A Play session translates a shader and records pipeline keys in the install-root working
    /// directory, then the runtime rewrites the marker for the same GPU/driver/cache identity.
    fn grow_after_play(&self) {
        write(
            &self.root().join("shader_cache/spirv/grown.spv"),
            b"spv-grown",
        );
        let results = self.root().join("shader_cache/spirv/results.tsv");
        let mut text = fs::read_to_string(&results).unwrap();
        text.push_str("grown\t.\tfragment\n");
        write(&results, text);
        let mut keys = fs::read(&self.keys).unwrap_or_default();
        keys.extend_from_slice(b"NXPKEYS2-grown-record");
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

    fn empty_optional_preparation(&self) {
        let state = if self.game == GameKind::Xc1 {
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
}

fn windows_lifecycle(game: GameKind) {
    let fixture = WindowsFixture::install(game);
    assert!(
        fixture.ready().is_ready(),
        "{game:?} windows baseline: {:?}",
        fixture.ready()
    );
    assert!(fixture.step_complete(), "{game:?} windows baseline step");

    fixture.grow_after_play();
    let growth = fixture.ready();
    assert!(
        matches!(growth, PrepareReadiness::Maintenance(_)),
        "{game:?} windows growth: {growth:?}"
    );
    assert!(growth.playable(), "{game:?}");
    assert!(
        fixture.step_complete(),
        "{game:?} windows growth must not re-run the shaders step"
    );
    assert!(
        !shaders_pending_with_layout(&fixture.shader, game),
        "{game:?}"
    );

    fixture.empty_optional_preparation();
    let empty = fixture.ready();
    assert!(
        matches!(empty, PrepareReadiness::PrecompilePending(_)),
        "{game:?} windows empty: {empty:?}"
    );
    assert!(empty.playable());
    assert!(fixture.step_complete(), "{game:?} windows empty step");

    // A failed optional attempt remains playable through subsequent Play growth.
    let _ = fs::remove_file(prepare_signature_path(fixture.root()));
    write(
        &prepare_state_path(fixture.root()),
        marker(&key(2, 7, "GPU"), 2, 2, 0)
            .replace("complete: 1", "complete: 0")
            .as_bytes(),
    );
    write_failure_with_layout(
        game,
        fixture.root(),
        &fixture.exe,
        "the optional preparation crashed",
        &fixture.prepare,
    )
    .unwrap();
    fixture.grow_after_play();
    let failed_growth = fixture.ready();
    assert!(
        matches!(&failed_growth, PrepareReadiness::PrecompilePending(detail) if detail.contains("crashed")),
        "{game:?} windows failed growth: {failed_growth:?}"
    );
    assert!(failed_growth.playable());

    // A broken translation is still incomplete.
    fixture.corrupt_cache();
    assert!(
        !fixture.ready().playable(),
        "{game:?} windows missing cache"
    );
    assert!(!fixture.step_complete(), "{game:?}");

    // Restore a complete cache and current signature, then change the executable itself.
    write(&fixture.root().join("shader_cache/spirv/base.spv"), b"spv");
    write(
        &fixture.root().join("shader_cache/spirv/results.tsv"),
        b"hash\tgroup\tstage\nbase\t.\tvertex\n",
    );
    write(
        &prepare_state_path(fixture.root()),
        marker(&key(3, 9, "GPU"), 3, 3, 0).as_bytes(),
    );
    write_signature_with_layout(game, fixture.root(), &fixture.exe, &fixture.prepare).unwrap();
    assert!(fixture.ready().is_ready(), "{game:?} windows restored");
    let mut changed = fs::read(&fixture.exe).unwrap();
    changed[2] ^= 0xff;
    write(&fixture.exe, changed);
    let stale_exe = fixture.ready();
    assert!(
        matches!(&stale_exe, PrepareReadiness::Stale(detail) if detail.contains("executable")),
        "{game:?} windows exe change: {stale_exe:?}"
    );
    assert!(!fixture.step_complete(), "{game:?}");

    // A device change in the runtime marker is still incompatible.
    write(&fixture.exe, b"MZfixture");
    write_signature_with_layout(game, fixture.root(), &fixture.exe, &fixture.prepare).unwrap();
    write(
        &prepare_state_path(fixture.root()),
        marker(&key(3, 9, "OTHER-GPU"), 3, 3, 0).as_bytes(),
    );
    let device = fixture.ready();
    assert!(
        matches!(device, PrepareReadiness::Stale(_)),
        "{game:?} windows device: {device:?}"
    );
    assert!(!device.playable());
    assert!(!fixture.step_complete(), "{game:?}");

    // A deleted key file after a runtime marker rewrite is a missing required artifact.
    write(&fixture.exe, b"MZfixture");
    write(
        &prepare_state_path(fixture.root()),
        marker(&key(3, 9, "GPU"), 3, 3, 0).as_bytes(),
    );
    write_signature_with_layout(game, fixture.root(), &fixture.exe, &fixture.prepare).unwrap();
    fs::remove_file(&fixture.keys).unwrap();
    let after_delete = fixture.ready();
    if game == GameKind::Xc1 {
        // XB1 has no static program list: without recorded keys there is no offline work left.
        assert!(
            after_delete.is_ready(),
            "{game:?} windows deleted keys: {after_delete:?}"
        );
        assert!(fixture.step_complete(), "{game:?}");
    } else {
        assert!(
            matches!(&after_delete, PrepareReadiness::Stale(detail) if detail.contains("missing")),
            "{game:?} windows deleted keys: {after_delete:?}"
        );
        assert!(!after_delete.playable());
    }
}

#[test]
fn xb1_windows_setup_play_exit_readiness_refresh_play_again() {
    windows_lifecycle(GameKind::Xc1);
}

#[test]
fn xb2_windows_setup_play_exit_readiness_refresh_play_again() {
    windows_lifecycle(GameKind::Xc2);
}

#[test]
fn xb3_windows_setup_play_exit_readiness_refresh_play_again() {
    windows_lifecycle(GameKind::Xc3);
}

#[test]
fn xcx_windows_setup_play_exit_readiness_refresh_play_again() {
    windows_lifecycle(GameKind::Xcx);
}

#[test]
fn a_legacy_windows_xb2_signature_path_is_accepted_only_for_the_same_key_file() {
    let fixture = WindowsFixture::install(GameKind::Xc2);
    // Simulate a signature written by the pre-fix launcher, which resolved the XB2 key file under
    // `work/native` instead of the Windows Play working directory.
    let legacy = PrepareLayout::for_work_dir(fixture.root().join("work/native"));
    write_signature_with_layout(GameKind::Xc2, fixture.root(), &fixture.exe, &legacy).unwrap();
    let plain = PrepareLayout::for_work_dir(fixture.root());
    // Play records keys in the install-root working directory.
    write(
        &fixture.root().join("pipeline_keys.bin"),
        b"NXPKEYS2-grown-record",
    );
    let stale = launcher_core::setup::prepare_signature::readiness_with_layout(
        GameKind::Xc2,
        fixture.root(),
        &fixture.exe,
        &plain,
    );
    assert!(
        matches!(stale, PrepareReadiness::Stale(_)),
        "the legacy path is stale without the Windows alias: {stale:?}"
    );
    let grown = fixture.ready();
    assert!(
        matches!(grown, PrepareReadiness::Maintenance(_)),
        "the same configured key file is growth under the Windows layout: {grown:?}"
    );
    assert!(grown.playable());
    assert!(fixture.step_complete());
    // A different configured key file is a genuine key-path change.
    write(
        &fixture.root().join("nxrt.ini"),
        b"[nvn]\nprepare_cache = 1\npipeline_keys = other_keys.bin\n",
    );
    write(
        &fixture.root().join("other_keys.bin"),
        b"NXPKEYS2-other-file",
    );
    let changed = fixture.ready();
    assert!(
        matches!(&changed, PrepareReadiness::Stale(detail) if detail.contains("pipeline_keys.bin")),
        "a changed key path is stale: {changed:?}"
    );
    assert!(!changed.playable());
}

#[test]
fn xb1_windows_attempted_preparation_matches_the_shared_step_rule() {
    let root = TempDir::new("xb1-windows-attempted");
    let cache = root.0.join("shader_cache/spirv");
    write(&cache.join("base.spv"), b"spv");
    write(
        &cache.join("results.tsv"),
        b"hash\tgroup\tstage\nbase\t.\tvertex\n",
    );
    write(&root.0.join("build/prefilled"), b"fixture\n");
    write(&root.0.join("nxrt.ini"), b"[nvn]\nprepare_cache = 1\n");
    write(&root.0.join("xc1_boot.exe"), b"MZfixture");
    write(
        &root.0.join("pipeline_keys.bin"),
        b"NXPKEYS2\x00\x00\x00\x00\x00\x00\x00\x00record",
    );
    let prepare = launcher_core::setup::native_windows::prepare_layout(&root.0, GameKind::Xc1);

    // Recorded keys without any attempt: Play is allowed as maintenance, but the Setup step still
    // runs its first preparation attempt.
    let ready = launcher_core::setup::native_windows::shader_readiness(&root.0, GameKind::Xc1);
    assert!(
        matches!(ready, PrepareReadiness::Maintenance(_)),
        "{ready:?}"
    );
    assert!(ready.playable());
    assert!(!launcher_core::setup::native_windows::shaders_complete(
        &root.0,
        GameKind::Xc1
    ));

    // A failed attempt is pending and does not loop the shaders step.
    write_failure_with_layout(
        GameKind::Xc1,
        &root.0,
        &root.0.join("xc1_boot.exe"),
        "the optional preparation exited -11",
        &prepare,
    )
    .unwrap();
    let pending = launcher_core::setup::native_windows::shader_readiness(&root.0, GameKind::Xc1);
    assert!(
        matches!(pending, PrepareReadiness::PrecompilePending(_)),
        "{pending:?}"
    );
    assert!(pending.playable());
    assert!(launcher_core::setup::native_windows::shaders_complete(
        &root.0,
        GameKind::Xc1
    ));

    // A finished marker with a current signature is Ready and step-complete.
    write(
        &prepare_state_path(&root.0),
        marker(&key(2, 7, "GPU"), 2, 2, 0).as_bytes(),
    );
    write_signature_with_layout(
        GameKind::Xc1,
        &root.0,
        &root.0.join("xc1_boot.exe"),
        &prepare,
    )
    .unwrap();
    let finished = launcher_core::setup::native_windows::shader_readiness(&root.0, GameKind::Xc1);
    assert!(finished.is_ready(), "{finished:?}");
    assert!(launcher_core::setup::native_windows::shaders_complete(
        &root.0,
        GameKind::Xc1
    ));
}
