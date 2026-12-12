// SPDX-License-Identifier: GPL-3.0-or-later
//! Startup-performance tests.
//!
//! The library rows must not call `services::evaluate_install_root` while drawing: that stats the
//! *other* profile's remembered root on every page build, and a slow or disconnected mount would
//! block the UI thread. These tests exercise the behaviour without a window, a renderer, a clock
//! assumption or any real installation:
//!
//! * a view pass (onboarding, wide shell and the compact branch) performs **zero** metadata
//!   probes once the readiness cache exists;
//! * a theme-only change and an animation tick also perform zero probes;
//! * only explicit lifecycle points (explicit Refresh, a finished Setup, a profile switch) re-probe;
//! * the theme-token set is rebuilt at most once per state generation, not once per row.
//!
//! Fixtures live under `/tmp`; no process is started and no path outside the workspace is read.

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use launcher_core::config::install_config::{LauncherConfig, GAME_XB2, GAME_XB3};
use launcher_core::setup::{SetupRunState, SetupSnapshot, StepProgress};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{GameKind, InstallState};
use launcher_gui::services::{install_root_probe_count, GuiServices};
use launcher_gui::theme::ThemeChoice;
use launcher_gui::view::content;

/// The probe counter is process-global, so tests in this file run one at a time. Each integration
/// test binary is its own process, so other files cannot perturb it.
static SERIAL: Mutex<()> = Mutex::new(());

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-perf-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn config_with(path: &Path, records: &[(&str, &Path)]) {
    let mut config = LauncherConfig::default();
    for (game, root) in records {
        config.select(root, game, "", 1);
    }
    config.save(path).unwrap();
}

fn app_at(root: &Path, config: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    services.launcher_config_path = config.to_path_buf();
    App::new(services)
}

fn dual_root_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, App) {
    let xb2 = temp(&format!("{tag}-xb2"));
    let xb3 = temp(&format!("{tag}-xb3"));
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);
    let app = app_at(&xb2, &config);
    (xb2, xb3, config, app)
}

fn complete_snapshot() -> SetupSnapshot {
    SetupSnapshot {
        running: false,
        state: SetupRunState::Complete,
        steps: Vec::new(),
        overall: StepProgress { done: 1, total: 1 },
        log_tail: Vec::new(),
        error: None,
        log_path: PathBuf::from("/tmp/xc2-perf-setup.log"),
        jobs: 1,
    }
}

/// Warm the library cache once, then confirm that neither the wide shell, the compact shell nor
/// the onboarding page stats a remembered root. The removed XB3 directory makes a stale re-probe
/// observable: if the view probed it, `ready` would immediately turn false and the probe counter
/// would move.
#[test]
fn view_passes_do_not_probe_remembered_roots() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, mut app) = dual_root_fixture("view");
    assert!(app.game_library()[0].ready);
    assert!(app.game_library()[1].ready);

    // The other profile disappears after validation; the shell must keep drawing from the cache
    // until an explicit refresh says otherwise.
    std::fs::remove_dir_all(&xb3).unwrap();

    let before = install_root_probe_count();
    for _ in 0..40 {
        // wide shell (sidebar library + page)
        let _ = black_box(content(&app, iced::Size::new(1400.0, 900.0)));
        // compact shell (picker header + page)
        let _ = black_box(content(&app, iced::Size::new(800.0, 900.0)));
        // the library rows themselves
        let _ = black_box(app.game_library());
    }
    assert_eq!(
        install_root_probe_count(),
        before,
        "drawing must not call evaluate_install_root"
    );
    assert!(
        app.game_library()[1].ready,
        "a removed non-selected root is still the cached answer until an explicit refresh"
    );

    // Onboarding is the page shown while a remembered location is being validated. It must be
    // just as probe-free.
    app.install_state = InstallState::Locating { path: xb2.clone() };
    app.install_root = PathBuf::from("/xenoblade-launcher-unconfigured-no-install-root");
    app.install_root_explicit = false;
    let before = install_root_probe_count();
    for _ in 0..40 {
        let _ = black_box(content(&app, iced::Size::new(1400.0, 900.0)));
        let _ = black_box(app.game_library());
    }
    assert_eq!(
        install_root_probe_count(),
        before,
        "the onboarding page must not stat the other profile while validation runs"
    );

    let _ = std::fs::remove_dir_all(&xb2);
}

/// Theme/appearance changes and animation ticks redraw the shell but are not lifecycle events:
/// they must not re-probe the other profile.
#[test]
fn theme_changes_and_ticks_do_not_reprobe_the_library() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, mut app) = dual_root_fixture("theme");
    std::fs::remove_dir_all(&xb3).unwrap();

    let baseline = install_root_probe_count();
    for message in [
        Message::SystemTheme(iced::theme::Mode::Light),
        Message::SystemTheme(iced::theme::Mode::Dark),
        Message::ThemeSelected(ThemeChoice::Light),
        Message::ThemeSelected(ThemeChoice::Dark),
        Message::GameThemeSelected(launcher_gui::theme::GameThemeChoice::Xb3),
        Message::GameThemeSelected(launcher_gui::theme::GameThemeChoice::Auto),
        Message::MotionSelected(launcher_gui::theme::MotionChoice::Reduced),
        Message::MotionSelected(launcher_gui::theme::MotionChoice::Full),
        Message::ScaleUp,
        Message::ScaleReset,
        // An operation tick advances only the pulse, never the install cache.
        Message::SetupTick,
    ] {
        let _ = update(&mut app, message);
        let _ = black_box(content(&app, iced::Size::new(1400.0, 900.0)));
    }
    assert_eq!(
        install_root_probe_count(),
        baseline,
        "theme/animation-only redraws must not touch the filesystem"
    );
    assert!(
        app.game_library()[1].ready,
        "the cached readiness survives theme-only changes"
    );

    let _ = std::fs::remove_dir_all(&xb2);
}

/// Explicit Refresh / finished Setup / profile switch are the allowed invalidation points. They
/// re-probe once per remembered root and the removed folder then correctly reads as not ready.
#[test]
fn explicit_lifecycle_points_reprobe_and_update_readiness() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, mut app) = dual_root_fixture("invalidate");
    std::fs::remove_dir_all(&xb3).unwrap();
    assert!(app.game_library()[1].ready, "still the cached answer");

    // Explicit Refresh (the RefreshPreview message is the view's Refresh trigger).
    let before = install_root_probe_count();
    let _ = update(&mut app, Message::RefreshPreview);
    assert!(
        install_root_probe_count() > before,
        "an explicit refresh must re-probe the remembered roots"
    );
    assert!(
        !app.game_library()[1].ready,
        "after an explicit refresh the missing profile is not ready"
    );
    assert!(
        app.game_library()[0].ready,
        "the selected profile stays ready"
    );

    // A finished Setup is the other explicit rescan. Recreate XB3, then mark it missing again and
    // finish Setup: the cache must be rebuilt from disk.
    std::fs::create_dir_all(&xb3).unwrap();
    let _ = update(&mut app, Message::RefreshPreview);
    assert!(app.game_library()[1].ready);
    std::fs::remove_dir_all(&xb3).unwrap();
    let _ = update(&mut app, Message::SetupFinished(complete_snapshot()));
    assert!(
        !app.game_library()[1].ready,
        "a finished Setup re-probes the remembered roots"
    );

    // Switching profiles also rebuilds the per-game context and re-probes.
    std::fs::create_dir_all(&xb3).unwrap();
    let _ = update(&mut app, Message::RefreshPreview);
    assert!(app.game_library()[1].ready);
    std::fs::remove_dir_all(&xb3).unwrap();
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(!app.game_library()[1].ready);
    assert!(
        app.game_library()[0].ready,
        "the other profile's cached/root answer is still available after the switch"
    );

    let _ = std::fs::remove_dir_all(&xb2);
}

/// The production boot path must not touch a remembered root while constructing the window; the
/// answer arrives as a message and the row says "checking…" in the meantime. A stale answer for a
/// root the player changed is ignored.
#[test]
fn deferred_boot_probes_nothing_and_accepts_the_background_answer() {
    let _serial = SERIAL.lock().unwrap();
    let xb2 = temp("deferred-xb2");
    let xb3 = temp("deferred-xb3");
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);

    let mut services = GuiServices::headless(xb2.clone());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(xb2.clone());
    services.launcher_config_path = config.clone();
    let before = install_root_probe_count();
    let mut app = App::new_deferred(services);
    assert_eq!(
        install_root_probe_count(),
        before,
        "window construction must not stat a remembered root"
    );
    let task = app.library_readiness_task();
    assert_eq!(
        install_root_probe_count(),
        before,
        "creating the task must not run the probe on this thread"
    );
    drop(task);

    let library = app.game_library();
    assert!(library[0].ready && library[0].checked);
    assert!(
        !library[1].ready && !library[1].checked,
        "the other root is 'checking…', not a false 'needs attention'"
    );

    let _ = update(
        &mut app,
        Message::LibraryReadiness {
            game: GameKind::Xc3,
            path: xb3.clone(),
            ready: true,
        },
    );
    let library = app.game_library();
    assert!(library[1].ready && library[1].checked);

    let _ = update(
        &mut app,
        Message::LibraryReadiness {
            game: GameKind::Xc3,
            path: PathBuf::from("/tmp/xc2-perf-stale-root"),
            ready: false,
        },
    );
    assert!(
        app.game_library()[1].ready,
        "an answer for a root that is no longer remembered must be ignored"
    );

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

/// The startup-validation completion installs services the worker already built; it must not
/// rebuild them (or re-read the remembered mount) on the event-loop thread. The sentinel Python
/// path proves the prepared composition, not a sync `for_root_with_config`, was used.
#[test]
fn validation_uses_the_services_prepared_off_thread() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, mut app) = dual_root_fixture("prepared");
    app.install_state = InstallState::Locating { path: xb2.clone() };
    app.install_root = PathBuf::from("/xenoblade-launcher-unconfigured-no-install-root");
    app.install_root_explicit = false;
    app.pending_import = false;

    let sentinel = PathBuf::from("/sentinel/prepared-python");
    let mut sentinel_services = GuiServices::headless(xb2.clone());
    sentinel_services.python = sentinel.clone();
    let sentinel_app = App::new(sentinel_services);
    app.prepare_app_for_test(xb2.clone(), sentinel_app);

    let before = install_root_probe_count();
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: xb2.clone(),
            state: InstallState::Ready(xb2.clone()),
        },
    );
    assert_eq!(
        install_root_probe_count(),
        before,
        "the already-validated root must not be probed again"
    );
    assert_eq!(
        app.python, sentinel,
        "the prepared services must be installed instead of rebuilt synchronously"
    );
    assert_eq!(app.install_root, xb2);
    assert!(app.install_state.is_ready());
    assert!(!app.onboarding_visible());

    // A composition prepared for a folder the player changed is never installed.
    let (xb2b, xb3b, _config_b, mut app_b) = dual_root_fixture("prepared-stale");
    app_b.install_state = InstallState::Locating { path: xb2b.clone() };
    app_b.install_root = PathBuf::from("/xenoblade-launcher-unconfigured-no-install-root");
    app_b.install_root_explicit = false;
    let mut stale_services = GuiServices::headless(xb2b.clone());
    stale_services.python = sentinel.clone();
    let stale_app = App::new(stale_services);
    app_b.prepare_app_for_test(PathBuf::from("/tmp/xc2-perf-stale-root"), stale_app);
    let _ = update(
        &mut app_b,
        Message::InstallRootValidated {
            path: xb2b.clone(),
            state: InstallState::Ready(xb2b.clone()),
        },
    );
    assert_ne!(
        app_b.python, sentinel,
        "a composition for another folder must be discarded"
    );
    assert!(app_b.install_state.is_ready());

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb2b);
    let _ = std::fs::remove_dir_all(&xb3);
    let _ = std::fs::remove_dir_all(&xb3b);
}

/// The off-thread library answer and the off-thread startup shell race. The prepared shell is
/// built with every row pending, so installing it must carry over a readiness answer that had
/// already arrived instead of leaving the row on "checking…" for ever.
#[test]
fn a_library_answer_survives_the_startup_shell_install() {
    let _serial = SERIAL.lock().unwrap();
    let xb2 = temp("carry-xb2");
    let xb3 = temp("carry-xb3");
    let config = xb2.join("launcher.json");
    config_with(&config, &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)]);

    let build_services = || {
        let mut services = GuiServices::headless(xb2.clone());
        services.install_root_explicit = true;
        services.install_state = InstallState::Ready(xb2.clone());
        services.launcher_config_path = config.clone();
        services
    };

    // Boot: the selected root is still being verified, the other row is pending.
    let mut app = App::new_deferred(build_services());
    app.install_state = InstallState::Locating { path: xb2.clone() };
    app.install_root = PathBuf::from("/xenoblade-launcher-unconfigured-no-install-root");
    app.install_root_explicit = false;
    assert!(!app.game_library()[1].checked);

    // The readiness task answers before the startup shell is ready.
    let _ = update(
        &mut app,
        Message::LibraryReadiness {
            game: GameKind::Xc3,
            path: xb3.clone(),
            ready: true,
        },
    );
    assert!(app.game_library()[1].ready && app.game_library()[1].checked);

    // The worker's shell was built with every row pending; install it.
    let prepared = App::new_deferred(build_services());
    app.prepare_app_for_test(xb2.clone(), prepared);
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: xb2.clone(),
            state: InstallState::Ready(xb2.clone()),
        },
    );
    assert!(app.install_state.is_ready());
    let library = app.game_library();
    assert!(
        library[1].ready && library[1].checked,
        "the readiness answer must survive the shell install, not revert to 'checking…'"
    );

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

/// The onboarding bar must not look stopped while a slow remembered location is validated. The
/// tick that moves it is cheap, touches no filesystem and settles under reduced motion.
#[test]
fn onboarding_pulse_advances_while_a_location_is_being_validated() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, mut app) = dual_root_fixture("pulse");
    app.install_state = InstallState::Locating { path: xb2.clone() };
    app.install_root = PathBuf::from("/xenoblade-launcher-unconfigured-no-install-root");
    app.install_root_explicit = false;
    assert!(app.install_state.is_locating());

    let before = install_root_probe_count();
    let first = app.pulse();
    for _ in 0..4 {
        let _ = update(&mut app, Message::StartupTick);
    }
    assert_ne!(
        first,
        app.pulse(),
        "the pulse must move while validation runs"
    );
    assert_eq!(
        install_root_probe_count(),
        before,
        "the animation tick must not probe the remembered root"
    );

    let _ = update(
        &mut app,
        Message::MotionSelected(launcher_gui::theme::MotionChoice::Reduced),
    );
    let settled = app.pulse();
    for _ in 0..4 {
        let _ = update(&mut app, Message::StartupTick);
    }
    assert_eq!(
        app.pulse(),
        settled,
        "reduced motion keeps the onboarding bar settled by design"
    );

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

/// The token set is rebuilt once per (tone, skin, preferences) generation, not once per row.
#[test]
fn theme_tokens_are_computed_once_per_view_generation() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, mut app) = dual_root_fixture("tokens");

    let before = app.tokens_recomputations();
    for _ in 0..100 {
        let _ = black_box(content(&app, iced::Size::new(1400.0, 900.0)));
    }
    let rebuilt = app.tokens_recomputations() - before;
    assert!(
        rebuilt <= 1,
        "100 identical view passes rebuilt the token set {rebuilt} times"
    );

    // A real appearance change rebuilds exactly once and the values actually change.
    let dark = app.tokens();
    let _ = update(&mut app, Message::ThemeSelected(ThemeChoice::Light));
    let light = app.tokens();
    assert_ne!(dark.palette.background, light.palette.background);
    assert_ne!(dark.tone, light.tone);
    let after_change = app.tokens_recomputations();
    let _ = black_box(app.tokens());
    let _ = black_box(app.tokens());
    assert_eq!(
        app.tokens_recomputations(),
        after_change,
        "repeated reads after one change must reuse the cached tokens"
    );

    // A profile switch changes the automatic skin and therefore the cached token set.
    let xb2_tokens = app.tokens();
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    let xb3_tokens = app.tokens();
    assert_ne!(xb2_tokens.game.id, xb3_tokens.game.id);

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

/// A loose wall-clock guard: 200 complete view builds (including all token lookups and the
/// honeycomb parameters) stay far below a second on this host. This catches a reintroduced per-row
/// allocation/rebuild storm without depending on a particular machine speed.
#[test]
fn bounded_view_build_time() {
    let _serial = SERIAL.lock().unwrap();
    let (xb2, xb3, _config, app) = dual_root_fixture("timing");

    let started = Instant::now();
    for _ in 0..200 {
        let _ = black_box(content(&app, iced::Size::new(1400.0, 900.0)));
    }
    let elapsed = started.elapsed();
    eprintln!("200 complete view builds: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "200 view builds took {elapsed:?}; the per-row rebuild storm is back"
    );

    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}
