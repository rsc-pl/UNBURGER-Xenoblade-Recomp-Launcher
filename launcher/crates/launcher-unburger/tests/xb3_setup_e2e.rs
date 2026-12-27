// SPDX-License-Identifier: GPL-3.0-or-later
//! Real XB3 Setup/Play end-to-end contract, driven through the production
//! [`SetupSession`]/[`SystemRunner`] and [`PlaySession`] paths.
//!
//! This test needs an extracted XB3 dump and a local UNBURGER archive. It is ignored by
//! default so `cargo test --workspace` stays hermetic and offline. Run it explicitly:
//!
//! ```text
//! XC2_XB3_SOURCE=$HOME/Games/Xenoblade3 \
//! XC2_XB3_UNBURGER_ARCHIVE=<official XB3 UNBURGER archive> \
//! XC2_XB3_E2E_ROOT=/tmp/xb3-e2e-manual \
//! cargo test -p launcher-unburger --test xb3_setup_e2e -- --ignored --nocapture
//! ```
//!
//! The install root is always a new directory under the temporary filesystem. The game dump is
//! only read: `nup_dump/exefs` and `nup_dump/romfs` are linked read-only by the production ingest,
//! never copied, re-extracted or patched. Valid derived artifacts can be seeded from
//! `XC2_XB3_E2E_SEED` when set, and every stage still rechecks its own fingerprint.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use launcher_core::app_service::play::{PlaySession, PlaySessionConfig, PlaySnapshot};
use launcher_core::backend::xb3_native::Xb3NativeBackend;
use launcher_core::backend::{ExecutionBackend, GfxMode, InstallKind, LaunchRequest};
use launcher_core::game::GameKind;
use launcher_core::setup::doctor::read_nso_build_id;
use launcher_core::setup::session::{SetupSession, SetupSessionConfig, SetupSnapshot};
use launcher_core::setup::{
    BootstrapSource, GameInput, SetupMode, SetupRequest, SetupRunOptions, SetupRunState,
    StepRunState, TranslationHook,
};
use launcher_core::storage::StorageLayout;
use launcher_unburger::{Xb3CompatibilityContext, Xb3Paths, Xb3Provider, Xb3TranslationChoice};

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("launcher-unburger is three levels below the repository root")
        .to_path_buf()
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = fs::read_link(src)?;
        let _ = fs::remove_file(dst);
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dst)?;
        #[cfg(not(unix))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the e2e copy needs Unix symlinks",
        ));
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
        fs::set_permissions(dst, meta.permissions())?;
    }
    Ok(())
}

/// Copy one valid artifact only when the source really has it. Missing seeds are skipped; the
/// stage then produces the artifact itself rather than the test fabricating it.
fn seed(src: &Path, dst: &Path) {
    if !src.exists() {
        return;
    }
    println!("seed: {} -> {}", src.display(), dst.display());
    copy_tree(src, dst).unwrap_or_else(|error| {
        panic!(
            "could not seed {} from {}: {error}",
            dst.display(),
            src.display()
        )
    });
}

struct OwnedSetup {
    session: Option<SetupSession>,
}

impl OwnedSetup {
    fn start(
        request: SetupRequest,
        options: SetupRunOptions,
        hook: Option<Arc<dyn TranslationHook>>,
    ) -> Self {
        Self {
            session: Some(SetupSession::start(
                SetupSessionConfig {
                    request,
                    options,
                    native: launcher_core::setup::NativeLinuxSetup::detected(),
                    reset_shader_cache: false,
                },
                hook,
            )),
        }
    }

    fn snapshot(&self) -> SetupSnapshot {
        self.session
            .as_ref()
            .expect("the setup session is owned")
            .snapshot()
    }

    fn join(mut self) -> SetupSnapshot {
        self.session
            .take()
            .expect("the setup session is owned")
            .join()
    }
}

impl Drop for OwnedSetup {
    fn drop(&mut self) {
        // A panic must not detach a running worker: cancel and join it before the test process
        // goes away, so no Python/lifter/linker child is left behind.
        if let Some(session) = self.session.take() {
            session.cancel();
            let _ = session.join();
        }
    }
}

fn wait_setup(session: &OwnedSetup, limit: Duration, label: &str) -> SetupSnapshot {
    let started = Instant::now();
    let mut last = String::new();
    loop {
        let snapshot = session.snapshot();
        let line = format!(
            "{} {:?} {}/{} {}",
            snapshot.state.as_str(),
            snapshot
                .steps
                .iter()
                .find(|step| {
                    step.state == StepRunState::Running || step.state == StepRunState::Pending
                })
                .map(|step| step.id)
                .unwrap_or("-"),
            snapshot.overall.done,
            snapshot.overall.total,
            snapshot.error.clone().unwrap_or_default()
        );
        if line != last {
            println!("[{label}] {line}");
            last = line;
        }
        if !snapshot.running {
            println!("[{label}] finished: {:?}", snapshot.state);
            return snapshot;
        }
        if started.elapsed() > limit {
            session
                .session
                .as_ref()
                .expect("the setup session is owned")
                .cancel();
            panic!("[{label}] setup exceeded {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

struct LocalXb3Hook {
    archive: PathBuf,
}

impl TranslationHook for LocalXb3Hook {
    fn prepare_before_lift(
        &self,
        request: &SetupRequest,
        log: &mut dyn std::io::Write,
    ) -> Result<(), String> {
        let paths = Xb3Paths::new(request.install_root.clone());
        let main = paths.exefs_source().join("main");
        let build_id = read_nso_build_id(&main)
            .ok_or_else(|| format!("UNBURGER needs the ingested ExeFS {}", main.display()))?;
        let context = Xb3CompatibilityContext::new(build_id.clone());
        let provider =
            Xb3Provider::new(paths, request.python.clone(), request.payload_root.clone());
        let package = provider.select(
            &Xb3TranslationChoice::LocalArchive(self.archive.clone()),
            &context,
        )?;
        let _ = writeln!(
            log,
            "translation: local XB3 UNBURGER {} ({} bytes) for {build_id}",
            package.path.display(),
            package.validated.archive_bytes
        );
        let outcome = provider.install(&package, true)?;
        if !outcome.installed.enabled {
            return Err("XB3 UNBURGER installed but is not enabled".into());
        }
        let _ = writeln!(
            log,
            "translation: XB3 UNBURGER {} enabled, patch {:?}",
            outcome.installed.version, outcome.patch
        );
        Ok(())
    }
}

fn request(install: &Path, dump: &Path) -> SetupRequest {
    SetupRequest {
        python: PathBuf::from("/usr/bin/python3"),
        payload_root: install.join("app"),
        install_root: install.to_path_buf(),
        input: GameInput::Dump(dump.to_path_buf()),
        jobs: 8,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    }
}

fn options(install: &Path, resume: bool, translation: bool, harness: &Path) -> SetupRunOptions {
    SetupRunOptions {
        mode: SetupMode::Package,
        game: GameKind::Xc3,
        build_target: launcher_core::runtime::BuildTarget::LinuxGnu,
        native_build_script: None,
        native_runtime_root: None,
        native_upstream_root: None,
        translation,
        resume,
        force: Vec::new(),
        jobs: 8,
        install_root_explicit: true,
        run_upstream_doctor: false,
        free_data_bytes_override: None,
        free_cache_bytes_override: None,
        available_memory_override: Some(16 * 1024 * 1024 * 1024),
        min_free_bytes: 0,
        memory_limit_gb: None,
        data_dir: Some(install.join("work/e2e-data")),
        cache_dir: Some(install.join("work/e2e-cache")),
        bootstrap: BootstrapSource::None,
        bootstrap_expected_sha256: None,
        managed_venv: true,
        managed_python_payload: None,
        tools_root: None,
        shader_harness: Some(harness.to_path_buf()),
        allow_proton_shader_fallback: false,
        umu_run: None,
        proton_path: None,
        custom_prefix: None,
        require_shader_harness: true,
    }
}

fn print_steps(label: &str, snapshot: &SetupSnapshot) {
    println!("[{label}] steps:");
    for step in &snapshot.steps {
        println!(
            "  {:<12} {:<9} {}",
            step.id,
            step.state.as_str(),
            step.detail
        );
    }
}

fn main_test() {
    let source = env_path("XC2_XB3_SOURCE").unwrap_or_else(|| home().join("Games/Xenoblade3"));
    let dump = source.join("nup_dump");
    assert!(
        dump.join("exefs").join("main").is_file(),
        "{} has no nup_dump/exefs/main",
        source.display()
    );
    let archive = env_path("XC2_XB3_UNBURGER_ARCHIVE");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let install = env_path("XC2_XB3_E2E_ROOT")
        .unwrap_or_else(|| std::env::temp_dir().join(format!("xc2-xb3-e2e-{stamp}")));
    let install = install.join("install");
    let _ = fs::remove_dir_all(&install);
    fs::create_dir_all(&install).expect("create the e2e install root");

    println!("source:  {}", source.display());
    println!("install: {}", install.display());
    println!("archive: {archive:?}");

    // The payload is copied because the link script installs the XB3 sites and the two
    // maintained lifter corrections into it. The dump is never copied.
    seed(&source.join("app"), &install.join("app"));
    seed(
        &source.join("work/python-venv"),
        &install.join("work/python-venv"),
    );

    // Valid derived artifacts from the previous real run. They are only seeds: the stages below
    // recompute every fingerprint and rebuild anything that does not match. `install-manifest`,
    // `xc3_boot` and `nxrt.ini` are deliberately not seeded, so Setup must produce them.
    if let Some(seed_root) = env_path("XC2_XB3_E2E_SEED") {
        for relative in [
            "build/lift",
            "work/native/obj",
            "work/native/logs/lift-records.json",
            "shader_cache",
        ] {
            seed(&seed_root.join(relative), &install.join(relative));
        }
    }

    let harness = env_path("XC2_XB3_SHADER_HARNESS").unwrap_or_else(|| {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .unwrap_or_else(repo_root);
        cache
            .join("xenoblade-launcher")
            .join("shader-harness")
            .join("dist")
            .join("spirv_harness")
    });
    assert!(
        harness.is_file(),
        "no shader harness at {}",
        harness.display()
    );

    let translation = archive.is_some();
    let hook: Option<Arc<dyn TranslationHook>> = archive.as_ref().map(|path| {
        Arc::new(LocalXb3Hook {
            archive: path.clone(),
        }) as Arc<dyn TranslationHook>
    });

    // ---- run 1: fresh install -----------------------------------------------------------------
    let session = OwnedSetup::start(
        request(&install, &dump),
        options(&install, false, translation, &harness),
        hook.clone(),
    );
    wait_setup(&session, Duration::from_secs(4 * 3600), "fresh");
    let snapshot = session.join();
    print_steps("fresh", &snapshot);
    assert_eq!(
        snapshot.state,
        SetupRunState::Complete,
        "fresh Setup failed: {:?}\n{}",
        snapshot.error,
        fs::read_to_string(install.join("work/setup.log")).unwrap_or_default()
    );
    assert!(launcher_core::setup::xb3::xb3_native_ready(&install));
    assert!(launcher_core::setup::xb3::xb3_ingest_complete(&install));
    assert!(install.join("nxrt.ini").is_file());
    assert!(
        !install.join("launch.env").exists(),
        "XB3 must not write launch.env"
    );
    let ini = fs::read_to_string(install.join("nxrt.ini")).unwrap();
    assert!(!ini.contains("bf2.ard"), "{ini}");
    let setup_log = fs::read_to_string(install.join("work/setup.log")).unwrap_or_default();
    assert!(
        setup_log.contains("bf3.ard"),
        "the setup log never names the XB3 archive"
    );
    assert!(
        !setup_log.contains("no bf2.ard"),
        "the old XC2-only ingest failure appeared in a real XB3 run"
    );

    // ---- run 2: resume a partial install ------------------------------------------------------
    // `nxrt.ini` is the artifact the final stage owns. Removing it makes the install genuinely
    // partial; every earlier stage must be reused without rerunning, and only `done` may run.
    fs::remove_file(install.join("nxrt.ini")).expect("remove the done artifact");
    let session = OwnedSetup::start(
        request(&install, &dump),
        options(&install, true, translation, &harness),
        hook,
    );
    wait_setup(&session, Duration::from_secs(1800), "resume");
    let snapshot = session.join();
    print_steps("resume", &snapshot);
    assert_eq!(
        snapshot.state,
        SetupRunState::Complete,
        "resume Setup failed: {:?}",
        snapshot.error
    );
    for id in ["ingest", "translation", "lift", "link", "shaders"] {
        let step = snapshot
            .steps
            .iter()
            .find(|step| step.id == id)
            .expect("step is listed");
        assert_eq!(
            step.state,
            StepRunState::Skipped,
            "{id} reran on a resume with a valid artifact: {}",
            step.detail
        );
    }
    let done = snapshot
        .steps
        .iter()
        .find(|step| step.id == "done")
        .expect("done is listed");
    assert_eq!(done.state, StepRunState::Done);
    assert!(install.join("nxrt.ini").is_file());

    // ---- Play: the production backend plan and the production Play service -------------------
    let layout = StorageLayout::native_package_for(GameKind::Xc3, &install);
    let target = layout.launch_target(InstallKind::Package);
    let backend = Arc::new(Xb3NativeBackend::new());
    let request = LaunchRequest {
        safe_mode: false,
        fps: None,
        language: None,
        launch_env: Default::default(),
        extra_env: Default::default(),
        session_stamp: Some(stamp),
        gfx: GfxMode::Headless,
        sched: Default::default(),
    };
    let plan = backend
        .plan(&target, &request)
        .expect("the production XB3 backend plans a headless boot");
    println!("play program: {}", plan.program);
    println!("play args:    {}", plan.args.join(" "));
    println!("play cwd:     {}", plan.cwd.display());
    for (key, value) in plan.env.iter() {
        println!("play env:     {key}={value}");
        let upper = key.to_ascii_uppercase();
        assert!(
            !upper.contains("PROTON") && !upper.contains("WINE") && !upper.contains("UMU"),
            "a native XB3 plan leaked {key}"
        );
    }
    assert!(plan.program.ends_with("xc3_boot"));

    let play = PlaySession::start(PlaySessionConfig {
        target,
        request,
        backend: Arc::clone(&backend) as Arc<dyn launcher_core::backend::ExecutionBackend>,
        install_root: install.clone(),
        install_root_explicit: true,
    })
    .expect("the production Play service starts xc3_boot headless");
    let started = Instant::now();
    let mut final_snapshot: PlaySnapshot = play.snapshot();
    while final_snapshot.running && started.elapsed() < Duration::from_secs(45) {
        std::thread::sleep(Duration::from_millis(250));
        final_snapshot = play.snapshot();
    }
    if final_snapshot.running {
        play.cancel();
    }
    let final_snapshot = play.join();
    println!(
        "play state: {:?} pid={:?} exit={:?} log={}",
        final_snapshot.state,
        final_snapshot.pid,
        final_snapshot.exit_code,
        final_snapshot.log_path.display()
    );
    assert!(final_snapshot.pid.is_some(), "Play never spawned a process");
    assert!(
        final_snapshot.log_path.is_file(),
        "Play wrote no session log at {}",
        final_snapshot.log_path.display()
    );
    let play_log = fs::read_to_string(&final_snapshot.log_path).unwrap_or_default();
    println!(
        "play log tail:\n{}",
        play_log
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        play_log.contains("xc3_boot"),
        "the play log does not name xc3_boot"
    );
    // A spawn that dies during start-up would still satisfy the checks above. The runtime's own
    // frame lines prove the presented loop ran, which is what "Play works" means here.
    assert!(
        play_log.contains("frames in") && play_log.contains("fps"),
        "Play never presented a frame:\n{play_log}"
    );
    assert!(
        !play_log.contains("crash: HOST EXCEPTION"),
        "Play crashed:\n{play_log}"
    );

    println!("E2E_OK install={}", install.display());
    println!("resume log: {}", snapshot.log_path.display());
}

#[test]
#[ignore = "external XB3 dump + local UNBURGER archive; writes only under an isolated temporary directory"]
fn fresh_and_resume_setup_then_play_against_the_external_xb3_dump() {
    main_test();
}
