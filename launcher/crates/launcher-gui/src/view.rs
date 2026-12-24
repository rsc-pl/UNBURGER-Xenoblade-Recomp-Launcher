// SPDX-License-Identifier: GPL-3.0-or-later
//! Iced widgets. Every page is a function of the read-only view models in [`crate::model`].
//!
//! The view never calls a provider/engine method and never builds a command line. Controls that
//! would mutate the install are rendered disabled with the reason taken from the model.

use iced::widget::scrollable::{Direction as ScrollDirection, Scrollbar};
use iced::widget::text::Wrapping;
use iced::widget::{
    button, checkbox, column, container, pick_list, progress_bar, radio, row, scrollable, slider,
    space, stack, text, text_input, tooltip, Column, Row,
};
use iced::{Alignment, Border, Color, Element, Fill, Length, Padding, Theme};
use launcher_core::backend::BackendId;
use launcher_core::mods::options::OptionKind;
use launcher_core::mods::ModItem;
use launcher_core::proton_manager::available_bytes;
use launcher_core::setup::{MaintenanceScope, NupRunState, SetupMode, SetupSnapshot, StepRunState};
use launcher_core::voice::{VoiceDensity, VoicePackInfo, OFFICIAL_VOICE_URL};
use launcher_unburger::{CompatibilityView, ReleaseChoiceView};

use crate::app::App;
use crate::character_customization::{CharacterCustomizationPage, CharacterRow};
use crate::message::Message;
use crate::model::{
    about_facts, action_groups, filter_supported_actions, format_size, page_actions_with_downloads,
    play_card_order, setting_def, setting_matches_query, Action, ActionGroup, LogLevelChoice,
    PlayCard, StepState, TranslationSelection, UNBURGER_FORCE_TOOLTIP, UNBURGER_MOD_NAME,
    UNBURGER_VOICE_NAME, UNBURGER_VOICE_STEM,
};
use crate::nav::Tab;
use crate::theme::{self, GameThemeChoice, MotionChoice, StatusTone, ThemeChoice};

const CONTENT_MAX: f32 = 980.0;

pub fn view(app: &App) -> Element<'_, Message> {
    iced::widget::responsive(move |size| content(app, size)).into()
}

/// Build the complete page tree for one window size.
///
/// [`view`] defers this to the `responsive` widget, which only calls the closure during layout.
/// Keeping the size-dependent branch here lets a hermetic test time a real page build (every
/// token lookup, the library readiness cache and the honeycomb parameters) without a window or
/// renderer.
pub fn content<'a>(app: &'a App, size: iced::Size) -> Element<'a, Message> {
    if app.onboarding_visible() {
        onboarding_page(app)
    } else if size.width < 920.0 {
        compact(app, size)
    } else {
        wide(app, size)
    }
}

/// First-run / recovery screen. It replaces the tab shell until an installation directory has
/// been chosen and validated. Everything here is neutral guidance, never a red startup error.
fn onboarding_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new()
        .spacing(scale * 12.0)
        .max_width(760.0)
        .width(Fill);

    // The library must stay usable on the welcome/recovery screen too: selecting XB3 with no
    // root shows this page, and the player has to be able to switch back to XB2 without editing
    // the config. Profile switching is available before any folder is chosen.
    col = col.push(text("Library").size(scale * 12.0).color(muted(app)));
    let mut library = Column::new().spacing(scale * 3.0).width(Fill);
    for entry in app.game_library() {
        library = library.push(game_button(app, entry));
    }
    col = col.push(library);

    col = col.push(text("Welcome to Xenoblade Recomp Launcher").size(scale * 28.0));
    col = col.push(
        text("This launcher manages a Xenoblade recompilation. It never ships, downloads or decrypts game data. Select the game, then choose its own installation folder to begin.")
            .size(scale * 13.5)
            .color(muted(app)),
    );

    let locating = app.install_state.is_locating();
    if locating {
        col = col.push(
            text(app.onboarding_description())
                .size(scale * 13.0)
                .color(app.theme().palette().primary),
        );
        col = col.push(
            progress_bar(0.0..=1.0, 0.35)
                .girth(app.prefs.scale * 9.0)
                .style(theme::progress_style(app.tokens(), app.pulse())),
        );
    } else {
        col = col.push(
            text(app.onboarding_description())
                .size(scale * 13.0)
                .color(muted(app)),
        );
    }

    if let Some(notice) = &app.onboarding_notice {
        col = col.push(
            container(text(notice).size(scale * 12.0).color(muted(app)))
                .width(Fill)
                .padding(Padding::from([scale * 8.0, scale * 10.0]))
                .style(theme::panel_style(app.tokens())),
        );
    }
    if let Some(summary) = &app.onboarding_import_summary {
        col = col.push(text(summary).size(scale * 11.5).color(muted(app)));
    }

    let mut actions = Row::new().spacing(scale * 9.0);
    actions = actions.push(
        button(text("Create new installation").size(scale * 13.5))
            .padding(Padding::from([scale * 8.0, scale * 14.0]))
            .style(theme::primary_button(app.tokens()))
            .on_press(Message::PickInstallRoot),
    );
    actions = actions.push(
        button(text("Import existing installation").size(scale * 13.5))
            .padding(Padding::from([scale * 8.0, scale * 14.0]))
            .style(theme::secondary_button(app.tokens()))
            .on_press(Message::PickImportRoot),
    );
    col = col.push(actions);

    match &app.install_state {
        crate::model::InstallState::Unavailable { .. } => {
            col = col.push(
                button(text("Retry the remembered location").size(scale * 12.5))
                    .padding(Padding::from([scale * 6.0, scale * 10.0]))
                    .on_press(Message::RetryInstallRoot),
            );
        }
        crate::model::InstallState::Locating { .. } => {
            col = col.push(
                text("You can pick a different folder while the remembered one is being checked.")
                    .size(scale * 11.5)
                    .color(muted(app)),
            );
        }
        _ => {}
    }

    let override_note = if app.selected_game.runtime_available() {
        "Advanced: set XC2_INSTALL_ROOT or start the launcher with a folder argument to skip this screen. The current directory is never used implicitly."
    } else {
        "Advanced: this profile needs its own folder. The XB2 override never points XB3 at the XB2 installation, and the current directory is never used implicitly."
    };
    col = col.push(text(override_note).size(scale * 11.0).color(muted(app)));

    container(
        stack![
            honeycomb(app),
            container(
                scrollable(col)
                    .style(theme::scrollable_style(app.tokens()))
                    .height(Fill),
            )
            .width(Fill)
            .height(Fill)
            .padding(app.prefs.px(28.0)),
        ]
        .width(Fill)
        .height(Fill),
    )
    .width(Fill)
    .height(Fill)
    .style(theme::screen_style(app.tokens()))
    .into()
}

/// Sidebar geometry in unscaled logical pixels. The scrollbar is embedded (see
/// [`Scrollbar::spacing`]) so this gutter is reserved *inside* the scrollable viewport: nav rows
/// and their `Ctrl+N` shortcut labels never render underneath the scrollbar.
pub const SIDEBAR_WIDTH: f32 = 245.0;
pub const SIDEBAR_PADDING: f32 = 14.0;
pub const SIDEBAR_SCROLLBAR_WIDTH: f32 = 10.0;
pub const SIDEBAR_SCROLLBAR_SCROLLER_WIDTH: f32 = 8.0;
pub const SIDEBAR_SCROLLBAR_MARGIN: f32 = 1.0;
pub const SIDEBAR_SCROLLBAR_GAP: f32 = 4.0;
/// `Scrollbar::width + 2 * margin + spacing` reserved by an embedded scrollbar.
pub const SIDEBAR_SCROLLBAR_RESERVED: f32 =
    SIDEBAR_SCROLLBAR_WIDTH + SIDEBAR_SCROLLBAR_MARGIN * 2.0 + SIDEBAR_SCROLLBAR_GAP;

fn wide(app: &App, size: iced::Size) -> Element<'_, Message> {
    row![
        sidebar(app),
        container(
            stack![
                honeycomb(app),
                container(page(app, size))
                    .width(Fill)
                    .height(Fill)
                    .padding(app.prefs.px(24.0)),
            ]
            .width(Fill)
            .height(Fill),
        )
        .width(Fill)
        .height(Fill)
        .style(theme::screen_style(app.tokens())),
    ]
    .height(Fill)
    .into()
}

fn compact(app: &App, size: iced::Size) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let header = container(
        row![
            text("Xenoblade Recomp Launcher").size(scale * 18.0),
            pick_list(
                crate::model::GameKind::ALL.to_vec(),
                Some(app.selected_game),
                Message::GameSelected,
            )
            .style(theme::pick_list_style(app.tokens()))
            .width(Length::Fixed(scale * 90.0)),
            pick_list(app.visible_tabs(), Some(app.tab), Message::TabSelected)
                .style(theme::pick_list_style(app.tokens()))
                .width(Length::Fixed(scale * 190.0)),
            pick_list(
                ThemeChoice::ALL.to_vec(),
                Some(app.prefs.theme),
                Message::ThemeSelected
            )
            .style(theme::pick_list_style(app.tokens()))
            .width(Length::Fixed(scale * 130.0)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    )
    .width(Fill)
    .padding(scale * 12.0)
    .style(theme::header_style(app.tokens()));

    column![
        header,
        container(
            stack![
                honeycomb(app),
                container(page(app, size))
                    .width(Fill)
                    .height(Fill)
                    .padding(scale * 14.0),
            ]
            .width(Fill)
            .height(Fill),
        )
        .width(Fill)
        .height(Fill)
        .style(theme::screen_style(app.tokens())),
    ]
    .height(Fill)
    .into()
}

fn sidebar(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut nav = Column::new().spacing(scale * 3.0).width(Fill);
    for tab in app.visible_tabs() {
        nav = nav.push(nav_button(app, tab));
    }

    // The library is always visible and every profile stays selectable. Selecting one switches
    // the whole per-game context (root, Setup inputs, manifests, mods, saves, logs, shaders).
    let mut library = Column::new().spacing(scale * 3.0).width(Fill);
    for entry in app.game_library() {
        library = library.push(game_button(app, entry));
    }

    let panel = column![
        text("Xenoblade Recomp Launcher").size(scale * 19.0),
        text("Xenoblade · recomp launcher")
            .size(scale * 11.5)
            .color(muted(app)),
        space().height(scale * 6.0),
        text("Library").size(scale * 12.0).color(muted(app)),
        library,
        space().height(scale * 8.0),
        nav,
        space().height(Fill),
        text("Theme").size(scale * 12.0).color(muted(app)),
        pick_list(
            ThemeChoice::ALL.to_vec(),
            Some(app.prefs.theme),
            Message::ThemeSelected
        )
        .style(theme::pick_list_style(app.tokens()))
        .width(Fill),
        space().height(scale * 6.0),
        text("Interface scale").size(scale * 12.0).color(muted(app)),
        scale_controls(app),
        space().height(scale * 6.0),
        status_line(app),
    ]
    .spacing(scale * 5.0)
    .width(Fill);

    container(
        scrollable(panel)
            .style(theme::scrollable_style(app.tokens()))
            .direction(ScrollDirection::Vertical(
                Scrollbar::new()
                    .width(scale * SIDEBAR_SCROLLBAR_WIDTH)
                    .scroller_width(scale * SIDEBAR_SCROLLBAR_SCROLLER_WIDTH)
                    .margin(scale * SIDEBAR_SCROLLBAR_MARGIN)
                    // `spacing` embeds the scrollbar in layout instead of floating it over the
                    // nav rows, so the full row width stays clickable.
                    .spacing(scale * SIDEBAR_SCROLLBAR_GAP),
            ))
            .height(Fill),
    )
    .width(Length::Fixed(scale * SIDEBAR_WIDTH))
    .height(Fill)
    .padding(scale * SIDEBAR_PADDING)
    .style(theme::sidebar_style(app.tokens()))
    .into()
}

fn game_button<'a>(app: &'a App, entry: crate::model::GameLibraryEntry) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let state = if entry.ready {
        "ready"
    } else if entry.install_root.is_some() && !entry.checked {
        // The background probe has not answered yet. Never claim "needs attention" (or block the
        // draw on a stat) while a slow mount is still being checked.
        "checking…"
    } else if entry.install_root.is_some() {
        "needs attention"
    } else {
        "not configured"
    };
    let runtime = if entry.runtime_available {
        ""
    } else {
        " · runtime unavailable"
    };
    let content = Column::new()
        .spacing(scale * 1.0)
        .push(text(entry.game.label()).size(scale * 13.0).width(Fill))
        .push(
            text(format!("{state}{runtime}"))
                .size(scale * 9.5)
                .color(muted(app)),
        );
    let control = button(content)
        .padding(Padding::from([scale * 6.0, scale * 9.0]))
        .width(Fill)
        .on_press(Message::GameSelected(entry.game));
    if entry.selected {
        control.style(theme::nav_item(app.tokens(), true))
    } else {
        control.style(theme::nav_item(app.tokens(), false))
    }
    .into()
}

fn nav_button(app: &App, tab: Tab) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let selected = app.tab == tab;
    // Setup is a one-time onboarding destination once an installation is ready. Keep it
    // reachable (recompiles and repairs) but stop presenting it as a primary first-run step.
    let de_emphasized = tab == Tab::Setup && app.install_state.is_ready();
    let label = if de_emphasized {
        text(tab.label()).size(scale * 12.0).color(if selected {
            app.tokens().palette.text
        } else {
            muted(app)
        })
    } else {
        text(tab.label()).size(scale * 13.5)
    };
    let content = row![
        label.width(Fill),
        text(tab.shortcut()).size(scale * 10.5).color(muted(app)),
    ]
    .align_y(Alignment::Center);

    let control = button(content)
        .padding(Padding::from([scale * 7.0, scale * 9.0]))
        .width(Fill)
        .on_press(Message::TabSelected(tab));

    if selected {
        control.style(theme::nav_item(app.tokens(), true))
    } else {
        control.style(theme::nav_item(app.tokens(), false))
    }
    .into()
}

fn scale_controls(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    row![
        button(text("−").size(scale * 14.0))
            .padding(scale * 4.0)
            .on_press(Message::ScaleDown),
        text(format!("{}%", app.prefs.percent()))
            .size(scale * 12.0)
            .width(Fill)
            .align_x(Alignment::Center),
        button(text("+").size(scale * 14.0))
            .padding(scale * 4.0)
            .on_press(Message::ScaleUp),
        button(text("100%").size(scale * 11.0))
            .padding(scale * 4.0)
            .on_press(Message::ScaleReset),
    ]
    .spacing(scale * 3.0)
    .align_y(Alignment::Center)
    .into()
}

fn status_line(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    match &app.status {
        Some(status) if status.level == crate::model::StatusLevel::Error => text(&status.text)
            .size(scale * 11.0)
            .color(app.theme().palette().danger)
            .into(),
        Some(status) => text(&status.text)
            .size(scale * 11.0)
            .color(muted(app))
            .into(),
        None => text(if app.onboarding_visible() {
            "No installation directory selected."
        } else {
            "Read-only shell; no game process is started."
        })
        .size(scale * 11.0)
        .color(muted(app))
        .into(),
    }
}

fn page(app: &App, size: iced::Size) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut content = Column::new()
        .spacing(scale * 14.0)
        .width(Fill)
        .max_width(CONTENT_MAX);

    content = content.push(page_header(app));
    if let Some(status) = &app.status {
        content = content.push(status_banner(app, status));
    }
    content = content.push(match app.tab {
        Tab::Overview => overview_page(app),
        Tab::Play => play_page(app),
        Tab::Setup => setup_page(app),
        Tab::Graphics => settings_page(
            app,
            "Graphics",
            "Edits nxrt.ini graphics keys and writes them only when you press Save.",
            crate::model::graphics_setting_ids(),
        ),
        Tab::Audio => settings_page(
            app,
            "Audio",
            "Edits nxrt.ini audio keys and the controls.ini device after the game's first start.",
            &[
                "settings.audio_device",
                "settings.audio_channels",
                "settings.out_latency",
            ],
        ),
        Tab::Controls => controls_page(app),
        Tab::InGameFeatures => {
            let ids = crate::model::in_game_feature_setting_ids(app.selected_game);
            settings_page(
                app,
                "In-Game Features",
                "Edits nxrt.ini runtime switches. The game language maps to [system] language.",
                &ids,
            )
        }
        Tab::VoiceSubtitles => voice_page(app),
        Tab::CharacterCustomization => character_customization_page(app),
        Tab::Mods => mods_page(app),
        Tab::Compatibility => compatibility_page(app),
        Tab::Updates => updates_page(app),
        Tab::Diagnostics => diagnostics_page(app),
        Tab::About => about_page(app),
        Tab::Settings => settings_page(
            app,
            "Settings",
            "Edits launcher.json (language, jobs, folders, runner, startup behaviour) and the nxrt.ini save/log/controls paths. Unknown keys and comments in other files are never rewritten.",
            &[
                "config.lang",
                "config.jobs",
                "config.repo_dir",
                "config.game_dir",
                "config.dump_dir",
                "config.runner",
                "config.minimize_on_play",
                "config.skip_update_check",
                "settings.save_dir",
                "settings.controls",
                "settings.log_path",
            ],
        ),
    });
    if app.tab != Tab::Overview {
        content = content.push(play_footer(app));
    }
    content = content.push(actions_card(app, content_width(app, size.width)));

    scrollable(content)
        .style(theme::scrollable_style(app.tokens()))
        .height(Fill)
        .width(Fill)
        .into()
}

/// The approximate usable page width after the sidebar, page padding and content cap. It is
/// derived from the same numbers the layout uses, so the Actions card can pick a column count
/// without a second `responsive` layer or any filesystem work.
fn content_width(app: &App, window_width: f32) -> f32 {
    let scale = app.prefs.scale;
    let chrome = if window_width < 920.0 {
        scale * 14.0 * 2.0
    } else {
        scale * (SIDEBAR_WIDTH + 24.0 * 2.0)
    };
    (window_width - chrome).clamp(0.0, CONTENT_MAX)
}

fn page_header(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    column![
        text(app.tab.label()).size(scale * 26.0),
        text(app.tab.description())
            .size(scale * 13.5)
            .color(muted(app)),
    ]
    .spacing(scale * 3.0)
    .into()
}

fn status_banner<'a>(
    app: &'a App,
    status: &'a crate::model::StatusMessage,
) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let tokens = app.tokens();
    let (color, tone) = if status.level == crate::model::StatusLevel::Error {
        (tokens.palette.danger, StatusTone::Danger)
    } else {
        (tokens.palette.accent, StatusTone::Info)
    };
    container(text(&status.text).size(scale * 12.5).color(color))
        .width(Fill)
        .padding(Padding::from([scale * 8.0, scale * 10.0]))
        .style(theme::callout_style(tokens, tone))
        .into()
}

fn actions_card<'a>(app: &'a App, available_width: f32) -> Element<'a, Message> {
    let tokens = app.tokens();
    let mut available = page_actions_with_downloads(
        app.tab,
        &app.play_availability(),
        &app.setup_availability(),
        &app.import_availability(),
        &app.proton_download_availability(),
        &app.unburger_download_availability(),
    );
    filter_supported_actions(&mut available, app.selected_game);
    let mut actions = Vec::new();
    for mut action in available {
        if action.id == "updates.restart" {
            // The static action list cannot know whether a session owns the install; substitute
            // the live, cached decision here instead of touching the filesystem in the view.
            let label = if app.restart_pending {
                "Confirm restart"
            } else {
                "Restart launcher"
            };
            action = match app.restart_unavailable_reason() {
                Some(reason) => Action::disabled("updates.restart", label, reason),
                None => Action::enabled("updates.restart", label),
            };
        }
        actions.push(action);
    }
    // A failed readiness check that names repairable work gets its direct action beside the
    // normal controls, with the same label and scope the check produced.
    if matches!(app.tab, Tab::Overview | Tab::Play) {
        if let Some(maintenance) = app.maintenance_action() {
            actions.insert(
                0,
                Action::enabled(maintenance_action_id(maintenance.scope), maintenance.label),
            );
        }
    }
    let groups = action_groups(app.tab, actions);
    // Four group columns on a wide page, two when space tightens, one on a narrow window. Every
    // other page keeps one group but lays its buttons out in up to three columns.
    let group_columns = if app.tab == Tab::Play {
        responsive_columns(available_width, 850.0, 500.0, 4)
    } else {
        1
    };
    let button_columns = if app.tab == Tab::Play {
        1
    } else {
        responsive_columns(available_width, 850.0, 500.0, 3)
    };

    let grouped_subtitle = if app.tab == Tab::Play {
        "Grouped by task"
    } else {
        ""
    };
    let mut body = Column::new().spacing(tokens.spacing.md).width(Fill).push(
        row![
            text("Actions").size(tokens.typography.title),
            space().width(Fill),
            text(grouped_subtitle)
                .size(tokens.typography.small)
                .color(tokens.palette.text_muted),
        ]
        .align_y(Alignment::Center),
    );

    let mut index = 0;
    while index < groups.len() {
        let end = (index + group_columns).min(groups.len());
        let mut line = Row::new()
            .spacing(tokens.spacing.md)
            .width(Fill)
            .align_y(Alignment::Start);
        for group in &groups[index..end] {
            line = line.push(action_group_card(app, group, button_columns));
        }
        body = body.push(line);
        index = end;
    }

    container(body)
        .width(Fill)
        .padding(tokens.spacing.lg)
        .style(theme::card_style(tokens))
        .into()
}

fn responsive_columns(width: f32, four: f32, two: f32, max: usize) -> usize {
    if width >= four {
        max
    } else if width >= two {
        2.min(max)
    } else {
        1
    }
}

fn action_group_card<'a>(
    app: &'a App,
    group: &ActionGroup,
    button_columns: usize,
) -> Element<'a, Message> {
    let tokens = app.tokens();
    let show_header = group.id != "actions";
    let header = row![
        text(group.glyph)
            .size(tokens.typography.body)
            .color(tokens.palette.accent),
        text(group.title)
            .size(tokens.typography.label)
            .color(tokens.palette.text),
    ]
    .spacing(tokens.spacing.sm)
    .align_y(Alignment::Center);

    let mut column = Column::new().spacing(tokens.spacing.md).width(Fill);
    if show_header {
        column = column.push(header).push(
            container(space())
                .width(Fill)
                .height(Length::Fixed(1.0))
                .style(move |_| container::Style {
                    background: Some(theme::with_alpha(tokens.palette.accent, 0.28).into()),
                    ..container::Style::default()
                }),
        );
    }

    let mut index = 0;
    while index < group.actions.len() {
        let end = (index + button_columns).min(group.actions.len());
        let mut line = Row::new()
            .spacing(tokens.spacing.sm)
            .width(Fill)
            .align_y(Alignment::Start);
        for action in &group.actions[index..end] {
            line = line.push(action_button(app, action));
        }
        column = column.push(line);
        index = end;
    }

    container(column)
        .width(Fill)
        .padding(tokens.spacing.md)
        .style(theme::panel_style(tokens))
        .into()
}

/// One action control. Launch is the primary, filled control even inside its group; Stop uses the
/// danger style; every folder/utility/diagnostic action is a secondary control. All three use the
/// same padding, radius and icon-label rhythm so a group reads as one set.
fn action_button<'a>(app: &'a App, action: &Action) -> Element<'a, Message> {
    let tokens = app.tokens();
    let primary = action.id == "play.launch";
    let danger = action.id == "play.cancel";
    let icon_color = if primary {
        tokens.on_accent()
    } else if danger {
        tokens.palette.danger
    } else if action.is_enabled() {
        tokens.palette.accent
    } else {
        tokens.palette.disabled
    };
    let content = row![
        text(action_icon(action.id))
            .size(tokens.typography.body)
            .color(icon_color)
            .width(Length::Fixed(tokens.typography.body * 1.4)),
        text(action.label).size(tokens.typography.body).width(Fill),
    ]
    .spacing(tokens.spacing.sm)
    .align_y(Alignment::Center);

    let control = button(content)
        .width(Fill)
        .padding(Padding::from([tokens.spacing.md, tokens.spacing.lg]))
        .style(theme::button_style(
            tokens,
            if primary {
                theme::ButtonKind::Primary
            } else if danger {
                theme::ButtonKind::Danger
            } else {
                theme::ButtonKind::Secondary
            },
        ));
    let control = if action.is_enabled() {
        control.on_press(Message::PerformAction(action.id))
    } else {
        control
    };

    let mut column = Column::new()
        .spacing(tokens.spacing.xs)
        .width(Fill)
        .push(control);
    if let Some(reason) = action.reason() {
        column = column.push(
            text(reason.to_string())
                .size(tokens.typography.small)
                .color(tokens.palette.text_muted),
        );
    }
    column.into()
}

/// Stable action ids for the direct maintenance scopes. The id travels through the ordinary
/// action handler; the scope never has to be encoded in a message payload.
fn maintenance_action_id(scope: MaintenanceScope) -> &'static str {
    match scope {
        MaintenanceScope::ShaderCache => "maintenance.shaders",
        MaintenanceScope::Game => "maintenance.game",
        MaintenanceScope::Resume => "maintenance.resume",
    }
}

/// Text-only glyphs. No asset, icon font or dependency is added.
fn action_icon(id: &str) -> &'static str {
    match id {
        "play.launch" | "play.cancel" => "▶",
        "maintenance.shaders" | "maintenance.game" | "maintenance.resume" => "⟳",
        "play.refresh_preview" => "↻",
        "play.open_run_folder" => "⌂",
        "play.open_mods_folder" => "▣",
        "play.open_save_folder" => "▤",
        "play.open_voice_dir" => "♪",
        "play.import_saves" => "↓",
        "play.add_to_steam" => "★",
        "play.open_log" => "≡",
        "play.record_report" => "◈",
        "settings.save" => "✓",
        _ => "•",
    }
}

// ---------------------------------------------------------------------------------------------
// Overview (default landing page)
// ---------------------------------------------------------------------------------------------

fn overview_page(app: &App) -> Element<'_, Message> {
    let tokens = app.tokens();
    let scale = app.prefs.scale;
    let overview = app.overview();
    let play = app.play_availability();
    let mut page = Column::new().spacing(tokens.spacing.xl).width(Fill);

    // Title / artwork placeholder. The launcher never ships key art; a player-provided image can
    // replace this later without changing the readiness contract.
    let artwork = container(
        text("Artwork placeholder")
            .size(tokens.typography.small)
            .color(tokens.palette.text_muted),
    )
    .width(Length::Fixed(scale * 220.0))
    .height(Length::Fixed(scale * 132.0))
    .center_x(Length::Fixed(scale * 220.0))
    .center_y(Length::Fixed(scale * 132.0))
    .style(theme::artwork_style(tokens));

    let hero_text = column![
        text(overview.title.clone()).size(tokens.typography.display),
        text(overview.subtitle.clone())
            .size(tokens.typography.body)
            .color(tokens.palette.text_muted),
        text(match &overview.version {
            Some(version) => format!("Payload {version}"),
            None =>
                "Payload version unavailable (the payload identity could not be verified)".into(),
        })
        .size(tokens.typography.label)
        .color(tokens.palette.text_muted),
        text(overview.runtime.clone())
            .size(tokens.typography.label)
            .color(tokens.palette.text_muted),
    ]
    .spacing(tokens.spacing.sm)
    .width(Fill);

    page = page.push(panel(
        app,
        column![row![artwork, hero_text]
            .spacing(tokens.spacing.xl)
            .align_y(Alignment::Start),]
        .spacing(tokens.spacing.md)
        .width(Fill),
    ));

    // The single large Play action. Every other Play control calls the same availability.
    let maintenance = app.maintenance_action();
    let mut play_row = Row::new()
        .spacing(tokens.spacing.lg)
        .align_y(Alignment::Center);
    if play.running {
        play_row = play_row.push(
            button(text("Stop game").size(tokens.typography.title))
                .padding(Padding::from([tokens.spacing.md, tokens.spacing.xl]))
                .style(theme::secondary_button(app.tokens()))
                .on_press(Message::PlayCancel),
        );
    } else if play.enabled {
        play_row = play_row.push(
            button(text("Play").size(tokens.typography.title))
                .padding(Padding::from([tokens.spacing.md, tokens.spacing.xl]))
                .style(theme::primary_button(app.tokens()))
                .on_press(Message::PlayStart),
        );
    } else {
        if let Some(action) = &maintenance {
            play_row = play_row.push(
                button(text(action.label).size(tokens.typography.title))
                    .padding(Padding::from([tokens.spacing.md, tokens.spacing.xl]))
                    .style(theme::primary_button(app.tokens()))
                    .on_press(Message::MaintenanceStart(action.scope)),
            );
        }
        play_row = play_row.push(
            button(text("Play").size(tokens.typography.title))
                .padding(Padding::from([tokens.spacing.md, tokens.spacing.xl]))
                .style(theme::secondary_button(app.tokens())),
        );
    }
    play_row = play_row.push(
        text(overview.ready_line())
            .size(tokens.typography.body)
            .color(if play.enabled || play.running {
                tokens.palette.success
            } else {
                tokens.palette.danger
            }),
    );
    let mut play_body = Column::new()
        .spacing(tokens.spacing.sm)
        .width(Fill)
        .push(play_row);
    if let Some(action) = &maintenance {
        play_body = play_body.push(
            text(format!("{}: {}", action.label, action.detail))
                .size(tokens.typography.small)
                .color(tokens.palette.text_muted),
        );
    }
    page = page.push(panel(app, play_body));

    // Prominent launcher-update notification. It shows the same updater state and uses the same
    // install operation as the Updates page; it never downloads without this explicit action.
    let update = &overview.launcher_update;
    if update.available_version.is_some() {
        let available = update
            .available_version
            .clone()
            .unwrap_or_else(|| "newer release".into());
        let mut notice = Column::new().spacing(tokens.spacing.sm).width(Fill);
        notice = notice.push(
            row![
                badge(app, "UPDATE", true),
                text(format!("Launcher {available} is available")).size(tokens.typography.title),
            ]
            .spacing(tokens.spacing.md)
            .align_y(Alignment::Center),
        );
        notice = notice.push(
            text(format!(
                "Installed launcher {} · available {available}",
                update.installed_version
            ))
            .size(tokens.typography.body)
            .color(tokens.palette.text_muted),
        );
        if let Some(error) = &update.error {
            notice = notice.push(
                text(error.clone())
                    .size(tokens.typography.small)
                    .color(tokens.palette.danger),
            );
        }
        let busy = app.launcher_release_running();
        let game_running = app.restart_blockers().game_running;
        let can_install = update.available_version.is_some()
            && app
                .launcher_release
                .mutation_reason(busy, game_running)
                .is_none();
        let mut actions = Row::new().spacing(tokens.spacing.md);
        actions = actions.push(
            button(text("Release notes").size(tokens.typography.label))
                .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
                .style(theme::secondary_button(app.tokens()))
                .on_press(Message::LauncherReleaseShowNotes),
        );
        if update.managed {
            actions = actions.push(
                button(text("Update launcher").size(tokens.typography.label))
                    .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
                    .style(theme::primary_button(app.tokens()))
                    .on_press_maybe(
                        can_install.then_some(Message::LauncherReleaseInstallAvailable),
                    ),
            );
        } else {
            actions = actions.push(
                button(text("Download official release").size(tokens.typography.label))
                    .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
                    .style(theme::primary_button(app.tokens()))
                    .on_press(Message::LauncherReleaseOpenDownload),
            );
            notice = notice.push(
                text("This executable is not a managed AppImage, so it cannot be replaced in place. Download the official release image to enable automatic updates.")
                    .size(tokens.typography.small)
                    .color(tokens.palette.warning),
            );
        }
        notice = notice.push(actions);
        page = page.push(panel(app, notice));
    }

    // Persistent launcher-update row. The manual check stays reachable from Overview whether or
    // not a release is available; the notification above keeps its own install actions.
    let release_busy = app.launcher_release_running();
    let can_check_release = app.launcher_release.can_check(release_busy);
    let check_label = if release_busy {
        "Checking for updates…"
    } else {
        "Check for updates"
    };
    let mut release_controls = Row::new()
        .spacing(tokens.spacing.md)
        .align_y(Alignment::Center)
        .push(
            button(text(check_label).size(tokens.typography.label))
                .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
                .style(theme::secondary_button(app.tokens()))
                .on_press_maybe(can_check_release.then_some(Message::LauncherReleaseCheck)),
        )
        .push(
            button(text("Open Updates").size(tokens.typography.label))
                .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
                .style(theme::secondary_button(app.tokens()))
                .on_press(Message::TabSelected(Tab::Updates)),
        );
    if release_busy {
        release_controls = release_controls.push(
            text(app.launcher_release.progress_label())
                .size(tokens.typography.small)
                .color(tokens.palette.text_muted),
        );
    }
    let release_body = Column::new()
        .spacing(tokens.spacing.sm)
        .width(Fill)
        .push(text(overview.updates.clone()).size(tokens.typography.body))
        .push(release_controls)
        .into();
    page = page.push(panel_with_title(app, "Launcher updates", release_body));

    // Readiness details: one row per check, in contract order.
    let mut checks = Column::new().spacing(tokens.spacing.sm);
    for check in &overview.readiness.checks {
        checks = checks.push(
            row![
                badge(app, if check.ok { "PASS" } else { "NEEDS" }, check.ok),
                text(check.label.clone()).size(tokens.typography.label),
                text(check.detail.clone())
                    .size(tokens.typography.small)
                    .color(tokens.palette.text_muted),
            ]
            .spacing(tokens.spacing.md)
            .align_y(Alignment::Center),
        );
    }
    page = page.push(panel_with_title(app, "Readiness", checks.into()));

    // Quick facts and shortcuts.
    let mut facts = Column::new().spacing(tokens.spacing.sm);
    facts = facts.push(fact_row(
        app,
        "Game",
        &format!(
            "{} · {}",
            app.selected_game.label(),
            app.selected_game.support_note()
        ),
    ));
    facts = facts.push(fact_row(app, "Backend", &overview.backend));
    facts = facts.push(fact_row(
        app,
        "Compile target",
        app.setup_dispatch().build_target,
    ));
    if let Some(proton) = overview.proton.as_deref() {
        facts = facts.push(fact_row(app, "Proton", proton));
    }
    facts = facts.push(fact_row(app, "DLC", &overview.dlc));
    facts = facts.push(fact_row(app, "Translation", &overview.translation));
    if app.voice_subtitles_supported() {
        facts = facts.push(fact_row(app, "Voice subtitles", &overview.voice));
    }
    facts = facts.push(fact_row(app, "Updates", &overview.updates));
    facts = facts.push(fact_row(
        app,
        "Install root",
        &overview.install_root.display().to_string(),
    ));
    page = page.push(panel_with_title(app, "At a glance", facts.into()));

    page = page.push(
        row![
            quick_nav(app, "Setup", Tab::Setup),
            quick_nav(app, "Mods", Tab::Mods),
            quick_nav(app, "Compatibility", Tab::Compatibility),
            quick_nav(app, "Settings", Tab::Settings),
            quick_nav(app, "Details", Tab::Play),
        ]
        .spacing(tokens.spacing.md),
    );

    page.into()
}

/// Persistent Play footer on every page except Overview. It reads the same cached availability as
/// the large Overview action, so a tab switch can never reveal a different answer.
fn play_footer(app: &App) -> Element<'_, Message> {
    let tokens = app.tokens();
    let play = app.play_availability();
    let maintenance = app.maintenance_action();
    let summary = if play.running {
        play.reason
            .clone()
            .unwrap_or_else(|| "The game is running.".into())
    } else if play.enabled {
        "Ready to play.".to_string()
    } else if let Some(action) = &maintenance {
        format!(
            "{}: {}",
            play.reason.clone().unwrap_or_default(),
            action.detail
        )
    } else {
        play.reason
            .clone()
            .unwrap_or_else(|| "Not ready yet.".into())
    };
    let control = if play.running {
        button(text("Stop").size(tokens.typography.label))
            .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
            .style(theme::secondary_button(app.tokens()))
            .on_press(Message::PlayCancel)
    } else if play.enabled {
        button(text("Play").size(tokens.typography.label))
            .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
            .style(theme::primary_button(app.tokens()))
            .on_press(Message::PlayStart)
    } else {
        button(text("Play").size(tokens.typography.label))
            .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
            .style(theme::secondary_button(app.tokens()))
    };
    let mut controls = Row::new()
        .spacing(tokens.spacing.sm)
        .align_y(Alignment::Center);
    if let Some(action) = &maintenance {
        controls = controls.push(
            button(text(action.label).size(tokens.typography.label))
                .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
                .style(theme::primary_button(app.tokens()))
                .on_press(Message::MaintenanceStart(action.scope)),
        );
    }
    controls = controls.push(control);
    container(
        row![
            text("Play").size(tokens.typography.title),
            text(summary)
                .size(tokens.typography.small)
                .color(if play.enabled || play.running {
                    tokens.palette.success
                } else {
                    tokens.palette.text_muted
                }),
            space().width(Fill),
            controls,
        ]
        .spacing(tokens.spacing.md)
        .align_y(Alignment::Center),
    )
    .width(Fill)
    .padding(tokens.spacing.md)
    .style(card_style_for(app))
    .into()
}

fn panel<'a>(app: &App, body: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(body)
        .width(Fill)
        .padding(app.tokens().spacing.lg)
        .style(card_style_for(app))
        .into()
}

fn panel_with_title<'a>(
    app: &App,
    title: &str,
    body: Element<'a, Message>,
) -> Element<'a, Message> {
    let tokens = app.tokens();
    container(
        column![text(title.to_string()).size(tokens.typography.title), body]
            .spacing(tokens.spacing.md)
            .width(Fill),
    )
    .width(Fill)
    .padding(tokens.spacing.lg)
    .style(card_style_for(app))
    .into()
}

fn fact_row<'a>(app: &App, label: &str, value: &str) -> Element<'a, Message> {
    let tokens = app.tokens();
    row![
        text(label.to_string())
            .size(tokens.typography.label)
            .width(Length::Fixed(app.prefs.scale * 130.0)),
        text(value.to_string())
            .size(tokens.typography.small)
            .color(tokens.palette.text_muted),
    ]
    .spacing(tokens.spacing.sm)
    .into()
}

fn badge<'a>(app: &App, label: &str, ok: bool) -> Element<'a, Message> {
    let tokens = app.tokens();
    let color = if ok {
        tokens.palette.success
    } else {
        tokens.palette.danger
    };
    container(
        text(label.to_string())
            .size(tokens.typography.small)
            .color(color),
    )
    .padding(Padding::from([tokens.spacing.xs, tokens.spacing.md]))
    .style(theme::pill_style(tokens, color))
    .into()
}

fn quick_nav<'a>(app: &'a App, label: &str, tab: Tab) -> Element<'a, Message> {
    let tokens = app.tokens();
    button(text(label.to_string()).size(tokens.typography.label))
        .padding(Padding::from([tokens.spacing.sm, tokens.spacing.lg]))
        .style(theme::secondary_button(app.tokens()))
        .on_press(Message::TabSelected(tab))
        .into()
}

// ---------------------------------------------------------------------------------------------
// Play
// ---------------------------------------------------------------------------------------------

fn backend_choices<'a>(app: &'a App) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let mut selection = Row::new().spacing(scale * 8.0).align_y(Alignment::Center);
    // XB3 has no Windows/Zig link: on a Linux host, showing a Proton radio would promise an
    // artifact Setup cannot produce. Its backend row names the one real target instead.
    if app.selected_game == crate::model::GameKind::Xc3 && app.host_is_linux {
        selection = selection.push(
            text("Native Linux (x86_64-unknown-linux-gnu → xc3_boot) · the only XB3 target")
                .size(scale * 12.5),
        );
        return selection.into();
    }
    // Proton and the native ELF are Linux execution routes. A Windows host runs the native PE
    // directly, so it has one choice and no compatibility runner.
    let choices: &[(BackendId, &str)] = if app.host_is_linux {
        &[
            (BackendId::Proton, "Proton (Windows x86_64-gnu)"),
            (
                BackendId::NativeLinux,
                "Native Linux (x86_64-unknown-linux-gnu)",
            ),
        ]
    } else {
        &[(
            BackendId::NativeWindows,
            "Native Windows (x86_64-pc-windows-native)",
        )]
    };
    for (id, label) in choices {
        let selected = app.selected_backend == *id;
        let mark = if selected { "●" } else { "○" };
        selection = selection.push(
            button(text(format!("{mark} {label}")).size(scale * 12.5))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::BackendSelected(*id)),
        );
    }
    selection.into()
}

fn play_page(app: &App) -> Element<'_, Message> {
    let mut page = Column::new().spacing(app.prefs.scale * 12.0).width(Fill);
    for card_kind in play_card_order(app.play_advanced_open) {
        page = match card_kind {
            PlayCard::Play => page.push(play_intro_card(app)),
            PlayCard::ExecutionBackend => page.push(execution_backend_card(app)),
            PlayCard::AdvancedBackend => page.push(execution_backend_details(app)),
            PlayCard::PlanPreview => page.push(card(app, "Read-only plan preview", plan_card(app))),
            PlayCard::LaunchRequest => page.push(launch_request_card(app)),
            PlayCard::AdvancedToggle => page.push(advanced_details_toggle(app)),
            PlayCard::PlanNote => page.push(play_plan_note(app)),
            PlayCard::Files => {
                page.push(card(app, "Files, saves and reports", play_files_card(app)))
            }
        };
    }
    page.into()
}

/// The short Play card. The full session card with the exit code, paths and log tails lives on
/// Diagnostics.
fn play_intro_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut body = Column::new()
        .spacing(scale * 4.0)
        .push(text("1. Choose or create an installation on the welcome screen.").size(scale * 12.5))
        .push(text("2. Use Setup to import your dump or an existing installation.").size(scale * 12.5))
        .push(
            text("3. Press Launch game. The launcher starts the game only after an explicit installation choice and an existing executable.")
                .size(scale * 12.5),
        );
    if let Some(snapshot) = &app.play_snapshot {
        body = body.push(
            text(format!(
                "Current session: {}. Details are on Diagnostics.",
                snapshot.state_label()
            ))
            .size(scale * 12.0)
            .color(muted(app)),
        );
    }
    card(app, "Play", body.into())
}

fn execution_backend_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    card(
        app,
        "Execution backend",
        column![
            backend_choices(app),
            text("Both backends reuse the same dump, mods, shader cache and saves. Switching never reinstalls the game.")
                .size(scale * 11.5)
                .color(muted(app)),
            text(app.backend.summary()).size(scale * 11.5),
        ]
        .spacing(scale * 5.0)
        .into(),
    )
}

fn execution_backend_details(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut backend = Column::new().spacing(scale * 4.0);
    backend = backend.push(text(format!("Selection: {}", app.backend.summary())));
    match &app.backend.capability {
        Some(capability) => {
            backend = backend.push(text(format!(
                "{} capability: {}",
                capability.backend,
                if capability.available {
                    "available"
                } else {
                    "unavailable"
                }
            )));
            if let Some(reason) = &capability.reason {
                backend = backend.push(error_text(app, reason));
            }
            for detail in &capability.details {
                backend = backend.push(list_text(app, detail));
            }
        }
        None => {
            if let Some(reason) = &app.backend.selection_error {
                backend = backend.push(error_text(app, reason));
            }
        }
    }
    if let Some(reason) = &app.backend.plan_error {
        backend = backend.push(error_text(app, reason));
    }
    card(app, "Execution backend", backend.into())
}

fn launch_request_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut request = Column::new().spacing(scale * 4.0);
    request = request.push(text(format!(
        "FPS request: {}",
        app.request
            .fps
            .map(|fps| fps.to_string())
            .unwrap_or_else(|| "60/60 default".into())
    )));
    request = request.push(text(format!(
        "Language request: {}",
        app.request.language.as_deref().unwrap_or("not set")
    )));
    request = request.push(text(format!(
        "launch.env entries: {}",
        app.request.launch_env.len()
    )));
    card(app, "Launch request", request.into())
}

fn advanced_details_toggle(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    button(
        text(if app.play_advanced_open {
            "Hide advanced details"
        } else {
            "Show advanced details"
        })
        .size(scale * 12.0),
    )
    .padding(Padding::from([scale * 5.0, scale * 9.0]))
    .on_press(Message::PlayAdvancedToggle)
    .into()
}

fn play_plan_note(app: &App) -> Element<'_, Message> {
    text("The plan is resolved by launcher-core; the application service starts it only after an explicit install root and an existing executable are present.")
        .size(app.prefs.scale * 12.0)
        .color(muted(app))
        .into()
}

fn play_files_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 4.0);
    col = col.push(code_line(
        app,
        "run folder",
        &app.layout.shared.root.display().to_string(),
    ));
    col = col.push(code_line(
        app,
        "save account",
        &app.layout.shared.save.join("account").display().to_string(),
    ));
    col = col.push(code_line(
        app,
        "reports",
        &app.layout
            .shared
            .root
            .join("work/reports")
            .display()
            .to_string(),
    ));
    if let Some(plan) = &app.steam_plan {
        col = col.push(list_text(
            app,
            &format!("Steam shortcut plan: {}", plan.display()),
        ));
        if !app.steam_accounts.is_empty() {
            let accounts: Vec<String> = app
                .steam_accounts
                .iter()
                .map(|account| account.account.clone())
                .collect();
            col = col.push(
                row![
                    text("Steam account").size(scale * 11.5),
                    pick_list(
                        accounts,
                        app.steam_account.clone(),
                        Message::SteamAccountSelected
                    )
                    .style(theme::pick_list_style(app.tokens()))
                    .text_size(scale * 12.0),
                ]
                .spacing(scale * 8.0)
                .align_y(Alignment::Center),
            );
            if app.steam_write_pending {
                col = col.push(
                    text("Confirm: this rewrites shortcuts.vdf for the selected account and makes a backup first. Steam must be closed.")
                        .size(scale * 11.0)
                        .color(app.tokens().palette.warning),
                );
                col = col.push(
                    row![
                        button(text("Write now").size(scale * 12.0))
                            .padding(Padding::from([scale * 5.0, scale * 9.0]))
                            .on_press(Message::SteamWriteConfirm),
                        button(text("Cancel").size(scale * 12.0))
                            .padding(Padding::from([scale * 5.0, scale * 9.0]))
                            .on_press(Message::SteamWriteCancel),
                    ]
                    .spacing(scale * 8.0),
                );
            } else if app.steam_remove_pending {
                col = col.push(
                    text("Confirm: only this launcher's entry is removed and a backup is made first.")
                        .size(scale * 11.0)
                        .color(app.tokens().palette.warning),
                );
                col = col.push(
                    row![
                        button(text("Remove now").size(scale * 12.0))
                            .style(theme::danger_button(app.tokens()))
                            .padding(Padding::from([scale * 5.0, scale * 9.0]))
                            .on_press(Message::SteamRemoveConfirm),
                        button(text("Cancel").size(scale * 12.0))
                            .padding(Padding::from([scale * 5.0, scale * 9.0]))
                            .on_press(Message::SteamRemoveCancel),
                    ]
                    .spacing(scale * 8.0),
                );
            } else {
                col = col.push(
                    row![
                        button(text("Write to selected account…").size(scale * 12.0))
                            .padding(Padding::from([scale * 5.0, scale * 9.0]))
                            .on_press(Message::SteamWriteRequest),
                        button(text("Remove from selected account…").size(scale * 12.0))
                            .padding(Padding::from([scale * 5.0, scale * 9.0]))
                            .on_press(Message::SteamRemoveRequest),
                    ]
                    .spacing(scale * 8.0),
                );
            }
        } else {
            col = col.push(
                text("No Steam account was discovered. The plan is still ready for manual import.")
                    .size(scale * 11.0)
                    .color(muted(app)),
            );
        }
        if let Some(notice) = &app.steam_notice {
            col = col.push(text(notice.clone()).size(scale * 11.0).color(muted(app)));
        }
    }
    if let Some(report) = &app.recorded_report {
        col = col.push(list_text(
            app,
            &format!("Last recorded report: {}", report.json.display()),
        ));
    }
    col = col.push(
        text("Opening files and recording reports is read-only except for the report/plan files written under work/. Save import writes only save/account and keeps a backup of replaced files.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    col.into()
}

fn play_session_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let Some(snapshot) = &app.play_snapshot else {
        return text("No game session has been started in this launcher run.")
            .size(scale * 12.5)
            .color(muted(app))
            .into();
    };
    let mut col = Column::new().spacing(scale * 3.0);
    col = col.push(text(snapshot.state_label()).size(scale * 13.5).color(
        if snapshot.state == launcher_core::app_service::PlayRunState::Failed {
            app.theme().palette().danger
        } else {
            app.theme().palette().primary
        },
    ));
    let pid = snapshot
        .pid
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "none".into());
    col = col.push(code_line(app, "pid", &pid));
    let exefs = launcher_core::backend::effective_exefs(&app.layout.shared.root);
    col = col.push(code_line(
        app,
        "exefs",
        &format!("{} ({})", exefs.path.display(), exefs.label()),
    ));
    let exit = snapshot
        .exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "not exited".into());
    col = col.push(code_line(app, "exit code", &exit));
    col = col.push(code_line(
        app,
        "session log",
        &snapshot.log_path.display().to_string(),
    ));
    col = col.push(code_line(
        app,
        "stderr log",
        &snapshot.stderr_path.display().to_string(),
    ));
    if let Some(error) = &snapshot.error {
        col = col.push(error_text(app, error));
    }
    col = col.push(tail_block(app, "log tail", &snapshot.log_tail));
    col = col.push(tail_block(app, "stderr tail", &snapshot.stderr_tail));
    col.into()
}

fn tail_block<'a>(app: &App, title: &str, lines: &[String]) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    if lines.is_empty() {
        return text(format!("{title}: no lines yet"))
            .size(scale * 11.0)
            .color(muted(app))
            .into();
    }
    let mut col = Column::new().spacing(scale * 1.0);
    col = col.push(
        text(format!("{title} ({} line(s))", lines.len()))
            .size(scale * 11.0)
            .color(muted(app)),
    );
    for line in lines {
        col = col.push(text(line.clone()).size(scale * 11.0));
    }
    col.into()
}

fn plan_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let Some(plan) = &app.backend.plan else {
        return text("No launch plan is available for this install.")
            .size(scale * 12.5)
            .color(muted(app))
            .into();
    };
    let mut col = Column::new().spacing(scale * 3.0);
    col = col.push(code_line(app, "program", &plan.program));
    col = col.push(code_line(app, "cwd", &plan.cwd.display().to_string()));
    for (index, arg) in plan.args.iter().enumerate() {
        col = col.push(code_line(app, &format!("arg[{index}]"), arg));
    }
    for (key, value) in &plan.env {
        col = col.push(code_line(app, key, value));
    }
    for key in &plan.env_remove {
        col = col.push(code_line(app, "env_remove", key));
    }
    for note in &plan.notes {
        col = col.push(list_text(app, note));
    }
    col.into()
}

fn code_line<'a>(app: &App, label: &str, value: &str) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    row![
        text(label.to_string())
            .size(scale * 11.5)
            .color(muted(app))
            .width(Length::Fixed(scale * 130.0)),
        text(value.to_string()).size(scale * 12.0),
    ]
    .spacing(scale * 6.0)
    .into()
}

// ---------------------------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------------------------

fn setup_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut page = Column::new().spacing(scale * 12.0).width(Fill);
    // Numbering is dynamic: hidden sections (Proton/UMU for the native backend) do not leave a
    // gap, and the backend selector is a prominent section before compatibility and the summary.
    // The ordered list lives in the model so the view-model tests assert the same numbering.
    let sections = crate::model::setup_sections(app.selected_backend, app.setup_advanced_open);
    let section = |id: &str| {
        sections
            .iter()
            .find(|section| section.id == id)
            .map(|section| section.number)
            .unwrap_or(0)
    };
    page = page.push(installation_location_card(app, section("location")));
    if app.pending_nup.as_ref().is_some_and(|plan| {
        matches!(
            plan.decision,
            crate::model::NupImportDecision::SwitchProfile { .. }
        )
    }) {
        page = page.push(nup_switch_card(app));
    }
    page = page.push(game_source_card(app, section("source")));
    if app.selected_game.runtime_available() {
        page = page.push(setup_backend_card(app, section("backend")));
    } else {
        page = page.push(game_runtime_notice_card(app, section("backend")));
    }
    page = page.push(card(
        app,
        &format!("{}. Game version and components", section("version")),
        dump_card(app),
    ));
    page = page.push(translation_card(app, section("translation")));
    if app.selected_backend == BackendId::Proton {
        page = page.push(setup_proton_card(app, section("compatibility")));
    }
    if app.setup_advanced_open {
        page = page.push(setup_advanced_card(app, section("advanced")));
        page = page.push(
            button(text("Hide advanced options").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::SetupAdvancedToggle),
        );
    } else {
        page = page.push(
            button(text("Show advanced options").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::SetupAdvancedToggle),
        );
    }
    page = page.push(setup_summary_card(app, section("summary")));
    page = page.push(card(
        app,
        &format!("{}. Setup execution", section("execution")),
        setup_run_card(app),
    ));
    page.into()
}

fn game_runtime_notice_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 5.0).width(Fill);
    col = col.push(warning_text(
        app,
        &format!(
            "{} profile: file extraction and local UNBURGER staging are available; no runtime adapter is wired.",
            app.selected_game
        ),
    ));
    col = col.push(
        text(app.selected_game.support_note())
            .size(scale * 11.5)
            .color(muted(app)),
    );
    col = col.push(
        text("A .nup is identified from its title table before extraction and is never written into another game's installation. Lift, compile, link and shader prefill stay disabled with this exact reason; they are not faked or marked complete.")
            .size(scale * 11.5)
            .color(muted(app)),
    );
    if let Some(identity) = &app.nup_identity {
        if let Some(base) = identity.base() {
            col = col.push(code_line(
                app,
                "base ExeFS title",
                &format!("{:016X} (version {})", base.title_id, base.version),
            ));
        }
        if let Some(data) = identity.data_title() {
            col = col.push(code_line(
                app,
                "game RomFS data title",
                &format!(
                    "{:016X} ({} bytes, becomes the `romfs` link)",
                    data.title_id, data.romfs_bytes
                ),
            ));
        }
        let addons = identity
            .titles
            .iter()
            .enumerate()
            .filter(|(index, title)| {
                !title.has_exefs && title.has_romfs && Some(*index) != identity.data_index
            })
            .map(|(_, title)| format!("{:016X}", title.title_id))
            .collect::<Vec<_>>();
        col = col.push(code_line(
            app,
            "add-on / DLC titles",
            &if addons.is_empty() {
                "none".to_string()
            } else {
                format!("{} → dlc/<id>/romfs", addons.join(", "))
            },
        ));
        if let Some(build) = &identity.main_build_id {
            col = col.push(code_line(app, "main Build ID", build));
        }
        let detected = identity
            .detected
            .map(|game| game.to_string())
            .unwrap_or_else(|| "not recognised".into());
        col = col.push(code_line(app, "detected profile", &detected));
        if app.selected_game == crate::model::GameKind::Xc3 {
            col = col.push(
                text("Expansion/Future Redeemed content is reported by its title id and extractor role; the launcher does not guess a DLC name from a hard-coded id.")
                    .size(scale * 11.0)
                    .color(muted(app)),
            );
        }
    }
    card(
        app,
        &format!("{number}. Runtime target and profile capabilities"),
        col.into(),
    )
}

fn nup_switch_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let message = app
        .pending_nup
        .as_ref()
        .map(|plan| plan.message.clone())
        .unwrap_or_else(|| "This .nup belongs to another profile.".into());
    let mut col = Column::new().spacing(scale * 5.0).width(Fill);
    col = col.push(warning_text(app, &message));
    col = col.push(
        text("Nothing has been extracted. The switch loads the other game's own installation root; you will be asked for a separate folder if none is configured.")
            .size(scale * 11.5)
            .color(muted(app)),
    );
    col = col.push(
        button(text("Switch profile and continue").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::NupSwitchGame),
    );
    card(app, "Wrong game for this profile", col.into())
}

fn setup_backend_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let dispatch = app.setup_dispatch();
    let mut col = Column::new().spacing(scale * 6.0).width(Fill);
    col = col.push(backend_choices(app));
    col = col.push(
        text(format!(
            "Selected: {} · compile target {}",
            dispatch.backend, dispatch.build_target
        ))
        .size(scale * 12.5),
    );
    col = col.push(
        text(
            "Choosing a backend only selects the compile/link target; it does not require the executable to exist yet. Setup creates exactly this target and never silently falls back to the other backend.",
        )
        .size(scale * 11.5)
        .color(muted(app)),
    );
    col = col.push(
        text(format!("Run: {}", dispatch.link_step))
            .size(scale * 11.0)
            .color(muted(app)),
    );
    if dispatch.proton_section_visible {
        col = col.push(
            text("The Proton/UMU section is shown below because this target runs the Windows executable under Proton.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
    } else {
        col = col.push(
            text("Native Linux does not use Proton, UMU, GE-Proton or a Wine prefix. Those Setup sections are hidden, not disabled.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
    }
    col = col.push(
        text("The choice is saved immediately in the launcher document; the game files and saves are not modified.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    card(app, &format!("{number}. Execution backend"), col.into())
}

fn installation_location_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 5.0).width(Fill);
    col = col.push(code_line(
        app,
        "Installation folder",
        &app.install_state
            .path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| app.install_root.display().to_string()),
    ));
    if app.install_root_explicit {
        col = col.push(
            text("This folder was chosen explicitly. Setup writes only inside it.")
                .size(scale * 11.5)
                .color(muted(app)),
        );
    } else {
        col = col.push(
            text(app.install_state.description())
                .size(scale * 11.5)
                .color(muted(app)),
        );
    }
    match available_bytes(&app.install_root) {
        Ok(bytes) => {
            col = col.push(
                text(format!(
                    "Free space: {} (a full package install needs several GiB).",
                    format_size(bytes)
                ))
                .size(scale * 11.5)
                .color(muted(app)),
            )
        }
        Err(_) => {
            col = col.push(
                text("Free space could not be read for this folder.")
                    .size(scale * 11.5)
                    .color(muted(app)),
            )
        }
    }
    col = col.push(
        button(text("Change installation location").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::ChangeInstallRoot),
    );
    col = col.push(text("Existing installation").size(scale * 13.0));
    col = col.push(existing_install_card(app));
    card(app, &format!("{number}. Installation location"), col.into())
}

fn game_source_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 6.0).width(Fill);
    col = col.push(
        text("Choose the game files. A .nup package is unpacked once and connected as the dump; the original file is never moved.")
            .size(scale * 11.5)
            .color(muted(app)),
    );
    col = col.push(input_row(
        app,
        ".nup package",
        &app.setup_inputs.nup,
        Message::PickNup,
    ));
    col = col.push(input_row(
        app,
        "Dump folder",
        &app.setup_inputs.dump,
        Message::PickDump,
    ));
    col = col.push(
        text("Advanced: separate ExeFS and RomFS folders are under Advanced options.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    card(app, &format!("{number}. Game source"), col.into())
}

fn setup_advanced_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mode = row![
        radio(
            "Standard installation (recommended)",
            SetupMode::Package,
            Some(app.setup_mode),
            Message::SetupModeSelected
        )
        .style(theme::radio_style(app.tokens())),
        radio(
            "Build from source (advanced)",
            SetupMode::Checkout,
            Some(app.setup_mode),
            Message::SetupModeSelected
        )
        .style(theme::radio_style(app.tokens())),
    ]
    .spacing(scale * 14.0);
    let mut col = Column::new().spacing(scale * 7.0).width(Fill);
    let mode_note = if app.selected_game.runtime_available() {
        "Standard installation uses the prebuilt Recomp package plus native Zig and needs no developer toolchain. Build from source uses a checkout and the developer toolchain."
    } else {
        "These build modes are shown for reference only; this profile has no runtime adapter, so neither mode can run."
    };
    col = col.push(text(mode_note).size(scale * 11.5).color(muted(app)));
    col = col.push(mode);
    col = col.push(input_row(
        app,
        "ExeFS folder",
        &app.setup_inputs.exefs,
        Message::PickExefs,
    ));
    col = col.push(input_row(
        app,
        "RomFS folder",
        &app.setup_inputs.romfs,
        Message::PickRomfs,
    ));
    col = col.push(card(app, "Linux build toolchain", native_link_card(app)));
    col = col.push(card(app, "Ordered checklist", checklist(app)));
    card(app, &format!("{number}. Advanced options"), col.into())
}

fn xc3_translation_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let facts = crate::model::unburger_game_view(crate::model::GameKind::Xc3);
    let mut col = Column::new().spacing(scale * 6.0).width(Fill);
    col = col.push(
        text(facts.note.clone())
            .size(scale * 12.0)
            .color(muted(app)),
    );
    col = col.push(code_line(app, "repository", facts.repo_url));
    col = col.push(code_line(app, "release", facts.release));
    col = col.push(code_line(app, "asset", facts.asset));
    if let Some(sha) = facts.sha256 {
        col = col.push(code_line(app, "sha256", sha));
    }
    col = col.push(code_line(app, "main Build ID", facts.main_build_id));
    col = col.push(code_line(
        app,
        "required game version",
        facts.required_game_version,
    ));
    col = col.push(code_line(app, "required language", facts.required_language));
    if let Some(bdat) = facts.bdat_files {
        col = col.push(code_line(app, "romfs bdat files", &bdat.to_string()));
    }
    if !facts.support_files.is_empty() {
        col = col.push(code_line(
            app,
            "support files",
            &facts.support_files.join(", "),
        ));
    }
    col = col.push(mode_button(
        app,
        "Original: no files, no IPS, no language change".into(),
        matches!(&app.translation.selection, TranslationSelection::Original),
        Some(Message::TranslationSelected(TranslationSelection::Original)),
    ));
    if facts.install_wired {
        col = col.push(mode_button(
            app,
            format!(
                "{}: latest compatible release",
                crate::model::UNBURGER_MOD_NAME
            ),
            matches!(
                &app.translation.selection,
                TranslationSelection::LatestCompatible
            ),
            Some(Message::TranslationSelected(
                TranslationSelection::LatestCompatible,
            )),
        ));
        if let Some(tag) = facts.recorded_release_tag() {
            // The recorded release is a real selectable choice; the provider still validates the
            // archive SHA-256 and the IPS Build ID before it installs anything.
            col = col.push(mode_button(
                app,
                format!("Recorded XB3 release {tag}"),
                matches!(
                    &app.translation.selection,
                    TranslationSelection::Release(selected) if selected == tag
                ),
                Some(Message::TranslationSelected(TranslationSelection::Release(
                    tag.to_string(),
                ))),
            ));
        }
    }
    col = col.push(
        row![
            text(
                app.translation
                    .local_archive
                    .as_ref()
                    .map(|path| format!("selected archive: {}", path.display()))
                    .unwrap_or_else(|| "no local XB3 archive selected".into())
            )
            .size(scale * 11.5)
            .color(muted(app))
            .width(Fill),
            button(text("Choose XB3 archive…").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::PickLocalArchive),
        ]
        .spacing(scale * 6.0)
        .align_y(Alignment::Center),
    );
    if let Some(installed) = &app.translation.xb3_installed {
        col = col.push(
            text(format!(
                "Installed: {} ({}) · enabled: {} · language: {}",
                installed.version,
                installed.release_tag,
                installed.enabled,
                installed.required_language
            ))
            .size(scale * 12.0)
            .color(app.theme().palette().success),
        );
    }
    col = col.push(code_line(
        app,
        "current game language",
        app.request.language.as_deref().unwrap_or("auto"),
    ));
    if let Some(reason) = &app.translation.unavailable {
        col = col.push(warning_text(app, reason));
    }
    col = col.push(
        text(format!(
            "Selected: {}. Setup checks compatibility with your game version, installs the translation, applies the executable patch before recompiling and selects the Japanese text slot.",
            app.translation.selection.label()
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );
    col = col.push(
        text("The official voice-subtitle pack belongs to XB2 and is not installed into an XB3 root. The vanilla exefs/ and romfs/ are only read.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    card(
        app,
        &format!("{number}. UNBURGER Re-translation Mod (XB3)"),
        col.into(),
    )
}

fn xc1_translation_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let facts = crate::model::unburger_game_view(crate::model::GameKind::Xc1);
    let mut col = Column::new().spacing(scale * 6.0).width(Fill);
    col = col.push(
        text("The official Xenoblade DE UNBURGER archive stages a RomFS override and an IPS32 for the Switch 2 main module. Setup installs the selected archive under mods/UNBURGER, applies its IPS to the staging ExeFS, then lifts and links the native xc1_boot. The archive covers the main story and Future Connected.")
            .size(scale * 12.0)
            .color(muted(app)),
    );
    col = col.push(code_line(app, "repository", facts.repo_url));
    col = col.push(code_line(app, "release", facts.release));
    col = col.push(code_line(app, "asset", facts.asset));
    col = col.push(code_line(app, "main Build ID", facts.main_build_id));
    col = col.push(code_line(
        app,
        "required game version",
        facts.required_game_version,
    ));
    col = col.push(code_line(app, "required language", facts.required_language));
    if let Some(bdat) = facts.bdat_files {
        col = col.push(code_line(app, "romfs bdat files", &bdat.to_string()));
    }
    col = col.push(mode_button(
        app,
        "Original: no files, no IPS, no language change".into(),
        matches!(&app.translation.selection, TranslationSelection::Original),
        Some(Message::TranslationSelected(TranslationSelection::Original)),
    ));
    col = col.push(mode_button(
        app,
        format!(
            "{}: latest compatible release",
            crate::model::UNBURGER_MOD_NAME
        ),
        matches!(
            &app.translation.selection,
            TranslationSelection::LatestCompatible
        ),
        Some(Message::TranslationSelected(
            TranslationSelection::LatestCompatible,
        )),
    ));
    if let Some(tag) = facts.recorded_release_tag() {
        col = col.push(mode_button(
            app,
            format!("Recorded XB1 DE release {tag}"),
            matches!(
                &app.translation.selection,
                TranslationSelection::Release(selected) if selected == tag
            ),
            Some(Message::TranslationSelected(TranslationSelection::Release(
                tag.to_string(),
            ))),
        ));
    }
    col = col.push(
        row![
            text(
                app.translation
                    .local_archive
                    .as_ref()
                    .map(|path| format!("selected archive: {}", path.display()))
                    .unwrap_or_else(|| "no local XB1 DE archive selected".into())
            )
            .size(scale * 11.5)
            .color(muted(app))
            .width(Fill),
            button(text("Choose XB1 DE archive…").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::PickLocalArchive),
        ]
        .spacing(scale * 6.0)
        .align_y(Alignment::Center),
    );
    if let Some(installed) = &app.translation.xb1_installed {
        col = col.push(
            text(format!(
                "Installed: {} ({}) · enabled: {} · language: {}",
                installed.version,
                installed.release_tag,
                installed.enabled,
                installed.required_language
            ))
            .size(scale * 12.0)
            .color(app.theme().palette().success),
        );
    }
    col = col.push(code_line(
        app,
        "current game language",
        app.request.language.as_deref().unwrap_or("auto"),
    ));
    if let Some(reason) = &app.translation.unavailable {
        col = col.push(warning_text(app, reason));
    }
    col = col.push(
        text(format!(
            "Selected: {}. Setup validates the archive against the installed main Build ID, stages the RomFS override and IPS, applies the patch before the native lift, and switches the text slot to Japanese.",
            app.translation.selection.label()
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );
    col = col.push(
        text("A Switch 1 archive (romfs/bdat/gb, no IPS) is rejected. The vanilla exefs/ and romfs/ are only read.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    card(
        app,
        &format!("{number}. UNBURGER Re-translation Mod (XB1 DE)"),
        col.into(),
    )
}

fn xcx_translation_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let facts = crate::model::unburger_game_view(crate::model::GameKind::Xcx);
    let mut col = Column::new().spacing(scale * 6.0).width(Fill);
    col = col.push(
        text("The official Xenoblade X DE UNBURGER archive stages a RomFS override and an IPS for the Switch 2 main module. Setup installs the selected archive under mods/UNBURGER, applies its IPS to the staging ExeFS, then lifts and links the native xcx_boot. The archive changes text only.")
            .size(scale * 12.0)
            .color(muted(app)),
    );
    col = col.push(code_line(app, "repository", facts.repo_url));
    col = col.push(code_line(app, "release", facts.release));
    col = col.push(code_line(app, "asset", facts.asset));
    col = col.push(code_line(app, "main Build ID", facts.main_build_id));
    col = col.push(code_line(
        app,
        "required game version",
        facts.required_game_version,
    ));
    col = col.push(code_line(app, "required language", facts.required_language));
    if let Some(bdat) = facts.bdat_files {
        col = col.push(code_line(app, "romfs bdat files", &bdat.to_string()));
    }
    col = col.push(mode_button(
        app,
        "Original: no files, no IPS, no language change".into(),
        matches!(&app.translation.selection, TranslationSelection::Original),
        Some(Message::TranslationSelected(TranslationSelection::Original)),
    ));
    col = col.push(mode_button(
        app,
        format!(
            "{}: latest compatible release",
            crate::model::UNBURGER_MOD_NAME
        ),
        matches!(
            &app.translation.selection,
            TranslationSelection::LatestCompatible
        ),
        Some(Message::TranslationSelected(
            TranslationSelection::LatestCompatible,
        )),
    ));
    if let Some(tag) = facts.recorded_release_tag() {
        col = col.push(mode_button(
            app,
            format!("Recorded XBX release {tag}"),
            matches!(
                &app.translation.selection,
                TranslationSelection::Release(selected) if selected == tag
            ),
            Some(Message::TranslationSelected(TranslationSelection::Release(
                tag.to_string(),
            ))),
        ));
    }
    col = col.push(
        row![
            text(
                app.translation
                    .local_archive
                    .as_ref()
                    .map(|path| format!("selected archive: {}", path.display()))
                    .unwrap_or_else(|| "no local XBX archive selected".into())
            )
            .size(scale * 11.5)
            .color(muted(app))
            .width(Fill),
            button(text("Choose XBX archive…").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::PickLocalArchive),
        ]
        .spacing(scale * 6.0)
        .align_y(Alignment::Center),
    );
    if let Some(installed) = &app.translation.xcx_installed {
        col = col.push(
            text(format!(
                "Installed: {} ({}) · enabled: {} · language: {}",
                installed.version,
                installed.release_tag,
                installed.enabled,
                installed.required_language
            ))
            .size(scale * 12.0)
            .color(app.theme().palette().success),
        );
    }
    col = col.push(code_line(
        app,
        "current game language",
        app.request.language.as_deref().unwrap_or("auto"),
    ));
    if let Some(reason) = &app.translation.unavailable {
        col = col.push(warning_text(app, reason));
    }
    col = col.push(
        text(format!(
            "Selected: {}. Setup validates the archive against the installed main Build ID, stages the RomFS override and IPS, applies the patch before the native lift, and selects the Japanese slot.",
            app.translation.selection.label()
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );
    col = col.push(
        text("A Switch 1 archive (romfs/bdat, no IPS) is rejected. The vanilla exefs/ and romfs/ are only read.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    card(
        app,
        &format!("{number}. UNBURGER Re-translation Mod (XBX DE)"),
        col.into(),
    )
}

fn setup_proton_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let active = app.proton.active.as_deref().unwrap_or("none installed yet");
    let mut col = Column::new().spacing(scale * 5.0).width(Fill);
    col = col.push(
        text(
            "Automatic: the launcher uses the newest installed compatible GE-Proton, or downloads the latest one when none is installed. External Proton runners are used read-only when no managed runner exists.",
        )
        .size(scale * 11.5)
        .color(muted(app)),
    );
    col = col.push(code_line(app, "managed runner", active));
    let availability = app.proton_download_availability();
    let running = app
        .proton_session
        .as_ref()
        .is_some_and(|session| session.is_running());
    let mut controls = Row::new().spacing(scale * 6.0);
    controls = controls.push(
        button(text("Discover latest GE-Proton").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe((!running && app.network_allowed).then_some(Message::ProtonCheck)),
    );
    let selected = app
        .proton_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.selected_version.clone());
    controls = controls.push(
        button(
            text(
                selected
                    .as_deref()
                    .map(|version| format!("Install GE-Proton {version}"))
                    .unwrap_or_else(|| "Install selected GE-Proton".into()),
            )
            .size(scale * 12.0),
        )
        .padding(Padding::from([scale * 5.0, scale * 9.0]))
        .on_press_maybe((availability.install.enabled).then_some(Message::ProtonInstall)),
    );
    if running {
        controls = controls.push(
            button(text("Cancel").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::ProtonCancel),
        );
    }
    col = col.push(controls);
    if let Some(reason) = &availability.install.reason {
        col = col.push(text(reason.clone()).size(scale * 11.0).color(muted(app)));
    }
    if let Some(snapshot) = &app.proton_snapshot {
        col = col.push(
            text(snapshot.message.clone())
                .size(scale * 11.0)
                .color(muted(app)),
        );
    }
    card(
        app,
        &format!("{number}. Proton / compatibility"),
        col.into(),
    )
}

fn setup_summary_card(app: &App, number: usize) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 4.0).width(Fill);
    for line in app.setup_summary_lines() {
        col = col.push(list_text(app, &line));
    }
    if let Some(plan) = &app.setup_plan {
        col = col.push(
            text(format!(
                "Confirmed plan: {} · {} · voice {} · {} · backend {} ({})",
                plan.source,
                plan.translation.label(),
                if plan.voice { "on" } else { "off" },
                plan.mode.as_str(),
                plan.backend,
                plan.build_target
            ))
            .size(scale * 11.0)
            .color(muted(app)),
        );
    }
    card(app, &format!("{number}. Installation summary"), col.into())
}

fn human_duration(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn dump_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 4.0);
    if let Some(snapshot) = &app.nup_snapshot {
        if snapshot.running || snapshot.state == NupRunState::Running {
            let mut row = Row::new().spacing(scale * 6.0);
            row = row.push(
                text(
                    snapshot
                        .operation()
                        .unwrap_or_else(|| "Extracting the .nup".into()),
                )
                .size(scale * 12.0),
            );
            if let (Some(rate), Some(eta)) = (snapshot.rate_bytes_per_sec, snapshot.eta_seconds) {
                row = row.push(
                    text(format!(
                        "{}/s · ETA {}",
                        format_size(rate),
                        human_duration(eta)
                    ))
                    .size(scale * 11.0)
                    .color(muted(app)),
                );
            }
            row = row.push(
                button(text("Cancel .nup").size(scale * 11.0))
                    .padding(Padding::from([scale * 3.0, scale * 7.0]))
                    .on_press(Message::NupCancel),
            );
            col = col.push(row);
            col = col.push(
                progress_bar(0.0..=1.0, snapshot.fraction())
                    .style(theme::progress_style(app.tokens(), app.pulse())),
            );
            if let Some(progress) = &snapshot.progress {
                col = col.push(
                    text(format!(
                        "{} · {}/{} files · {} / {}",
                        progress.component,
                        progress.files_done,
                        progress.files_total,
                        format_size(progress.bytes_done),
                        format_size(progress.bytes_total)
                    ))
                    .size(scale * 10.5)
                    .color(muted(app)),
                );
            }
        } else if let Some(report) = &snapshot.report {
            col = col.push(list_text(app, &report.summary()));
        }
    }
    if let Some(notice) = &app.nup_notice {
        col = col.push(list_text(app, notice));
    }
    match &app.dump_report {
        None => col = col.push(
            text("Choose a dump folder (or import a .nup), then use Validate game dump path. Validation is read-only and saves dump_dir only after it succeeds.")
                .size(scale * 11.5)
                .color(muted(app)),
        ),
        Some(report) => {
            col = col.push(
                text(report.summary())
                    .size(scale * 12.5)
                    .color(if report.usable() {
                        app.theme().palette().success
                    } else {
                        muted(app)
                    }),
            );
            for candidate in &report.candidates {
                let mark = if candidate.ok { "OK" } else { "NO" };
                col = col.push(text(format!(
                    "{mark} {} {}{}",
                    candidate.kind,
                    candidate.path.display(),
                    if candidate.version.is_empty() {
                        String::new()
                    } else {
                        format!(" (version {})", candidate.version)
                    }
                ))
                .size(scale * 11.5));
                for check in &candidate.checks {
                    col = col.push(text(format!(
                        "  {} {}",
                        if check.ok { "✓" } else { "✗" },
                        check.label
                    ))
                    .size(scale * 11.0)
                    .color(muted(app)));
                }
            }
            if !report.dlc.is_empty() {
                col = col.push(list_text(
                    app,
                    &format!("DLC found: {}", report.dlc.join(", ")),
                ));
            }
        }
    }
    col.into()
}

fn existing_install_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 4.0);
    col = col.push(
        text(if app.existing_install.importable_without_rebuild {
            "An existing install can be imported without recompiling; Start resumes at the missing step."
        } else if app.existing_install.available {
            "An existing install was found, but it does not satisfy the no-recompile import rules."
        } else {
            "No existing install was found under the selected root."
        })
        .size(scale * 11.5),
    );
    for line in &app.existing_install.lines {
        col = col.push(list_text(app, line));
    }
    col.push(
        text(format!(
            "Import offer: next step {}, migration needed {}.",
            app.existing_install.next_step, app.existing_install.needs_migration
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    )
    .into()
}

fn setup_run_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let running = app
        .setup_snapshot
        .as_ref()
        .is_some_and(SetupSnapshot::is_running);
    let setup = app.setup_availability();
    let import = app.import_availability();
    let controls = row![
        button(text("Start / resume").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe((setup.enabled).then_some(Message::SetupStart)),
        button(text("Pause").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(running.then_some(Message::SetupPause)),
        button(text("Cancel").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(running.then_some(Message::SetupCancel)),
        button(text("Import existing install").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(import.enabled.then_some(Message::SetupImport)),
    ]
    .spacing(scale * 8.0);

    let mut col = Column::new().spacing(scale * 7.0).width(Fill);
    col = col.push(controls);
    match (&setup.reason, &import.reason) {
        (Some(reason), _) => {
            col = col.push(text(reason.clone()).size(scale * 11.0).color(muted(app)));
        }
        (None, Some(reason)) if !running => {
            col = col.push(text(reason.clone()).size(scale * 11.0).color(muted(app)));
        }
        _ => {}
    }
    col = col.push(
        text(
            "Start uses the launcher-core SetupSession (SystemRunner): the service owns the process and the GUI polls its snapshot.",
        )
        .size(scale * 11.0)
        .color(muted(app)),
    );

    let Some(snapshot) = &app.setup_snapshot else {
        col = col.push(
            text("No Setup run has started in this launcher session.")
                .size(scale * 11.5)
                .color(muted(app)),
        );
        return col.into();
    };

    let fraction = snapshot.fraction();
    col = col.push(
        progress_bar(0.0..=1.0, fraction)
            .length(Fill)
            .girth(scale * 10.0)
            .style(theme::progress_style(app.tokens(), app.pulse())),
    );
    col = col.push(
        text(format!(
            "{} · {}/{} steps · {} job(s) · log {}",
            snapshot.state.as_str(),
            snapshot.overall.done,
            snapshot.overall.total,
            snapshot.jobs,
            snapshot.log_path.display()
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );
    let mut steps = Column::new().spacing(scale * 3.0);
    for step in &snapshot.steps {
        let (mark, color) = match step.state {
            StepRunState::Done | StepRunState::Skipped => ("OK", app.theme().palette().success),
            StepRunState::Failed | StepRunState::Cancelled => ("!!", app.theme().palette().danger),
            StepRunState::Running => ("..", app.theme().palette().primary),
            StepRunState::Pending => ("--", muted(app)),
        };
        let progress = step
            .progress
            .map(|progress| format!(" {}/{}", progress.done, progress.total))
            .unwrap_or_default();
        // The status and its description live on their own line so a long Setup detail (a
        // translation failure, a full path) wraps inside the card instead of pushing past the
        // status column and overlapping the title.
        let mut step_row = Column::new().spacing(scale * 1.0).width(Fill).push(
            row![
                text(mark)
                    .size(scale * 11.5)
                    .color(color)
                    .width(Length::Fixed(scale * 22.0)),
                text(format!("{}{progress}", step.title))
                    .size(scale * 11.5)
                    .width(Fill),
                text(step.state.as_str())
                    .size(scale * 10.5)
                    .color(muted(app)),
            ]
            .spacing(scale * 6.0)
            .align_y(Alignment::Center),
        );
        if !step.detail.is_empty() {
            step_row = step_row.push(
                text(step.detail.clone())
                    .size(scale * 10.5)
                    .color(muted(app))
                    .width(Fill)
                    .wrapping(Wrapping::Word),
            );
        }
        steps = steps.push(step_row);
    }
    col = col.push(steps);
    if let Some(error) = &snapshot.error {
        col = col.push(error_text(app, error));
    }
    col = col.push(
        text("Log tail (work/setup.log)")
            .size(scale * 11.5)
            .color(muted(app)),
    );
    let mut lines = Column::new().spacing(scale * 1.0);
    for line in &snapshot.log_tail {
        lines = lines.push(
            text(line.clone())
                .size(scale * 10.5)
                .font(iced::Font::MONOSPACE)
                .color(muted(app)),
        );
    }
    col = col.push(
        container(scrollable(lines).style(theme::scrollable_style(app.tokens())))
            .height(Length::Fixed(scale * 130.0))
            .width(Fill),
    );
    col.into()
}

fn input_row<'a>(
    app: &App,
    label: &str,
    path: &Option<std::path::PathBuf>,
    message: Message,
) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    row![
        text(label.to_string())
            .size(scale * 12.5)
            .width(Length::Fixed(scale * 115.0)),
        text(
            path.as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "not selected".into())
        )
        .size(scale * 12.0)
        .color(muted(app))
        .width(Fill),
        button(text("Choose…").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(message),
    ]
    .spacing(scale * 8.0)
    .align_y(Alignment::Center)
    .into()
}

fn checklist(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 7.0);
    for step in &app.setup_steps {
        let (mark, color) = match &step.state {
            StepState::Observed { .. } => ("OK", app.theme().palette().success),
            StepState::Blocked { .. } => ("!!", app.theme().palette().danger),
            StepState::Pending => ("..", muted(app)),
        };
        let requires = if step.requires.is_empty() {
            "no prerequisites".to_string()
        } else {
            format!("after {}", step.requires.join(", "))
        };
        col = col.push(
            row![
                text(mark)
                    .size(scale * 12.5)
                    .color(color)
                    .width(Length::Fixed(scale * 22.0)),
                column![
                    text(step.title).size(scale * 13.0),
                    text(format!("{} · {}", step.id, requires))
                        .size(scale * 11.0)
                        .color(muted(app)),
                ]
                .spacing(scale * 1.0)
                .width(Fill),
                text(step.state.label())
                    .size(scale * 11.5)
                    .color(muted(app)),
            ]
            .spacing(scale * 7.0)
            .align_y(Alignment::Center),
        );
    }
    col.into()
}

fn native_link_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 4.0);
    if !app.native_link.applicable {
        // The selected target does not use this adapter. Saying "unavailable" here would read as
        // a missing prerequisite and contradict a working native link.
        col = col.push(text(app.native_link.detail.clone()).size(scale * 11.5));
        return col.into();
    }
    col = col.push(text(if app.native_link.available {
        "Native Linux Zig path: available"
    } else {
        "Native Linux Zig path: unavailable"
    }));
    if let Some(reason) = &app.native_link.reason {
        col = col.push(text(reason.clone()).size(scale * 11.0).color(muted(app)));
    }
    col = col.push(list_text(app, &app.native_link.detail));
    if let Some(zig) = &app.native_link.zig {
        col = col.push(code_line(app, "zig", &zig.display().to_string()));
    }
    col.into()
}

// ---------------------------------------------------------------------------------------------
// Translation
// ---------------------------------------------------------------------------------------------

fn translation_card(app: &App, number: usize) -> Element<'_, Message> {
    if app.selected_game == crate::model::GameKind::Xc3 {
        return xc3_translation_card(app, number);
    }
    if app.selected_game == crate::model::GameKind::Xc1 {
        return xc1_translation_card(app, number);
    }
    if app.selected_game == crate::model::GameKind::Xcx {
        return xcx_translation_card(app, number);
    }
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 8.0).width(Fill);

    let Some(model) = &app.translation.model else {
        col = col.push(text("Translation").size(scale * 16.0));
        if let Some(version) = app.translation.installed_version() {
            // The provider supplies release metadata, not the installed state. An offline session
            // still reports what the manifest records instead of claiming the original game.
            col = col.push(
                text(format!("{UNBURGER_MOD_NAME} {version} is installed."))
                    .size(scale * 12.5)
                    .color(muted(app)),
            );
            col = col.push(
                text(if app.translation.selection.uses_translation() {
                    "The next Setup run keeps the installed translation selected."
                } else {
                    "Original game is selected for the next Setup run; the installed translation stays on disk."
                })
                .size(scale * 12.0),
            );
            return col.into();
        }
        col = col.push(
            text(
                app.translation
                    .unavailable
                    .as_deref()
                    .unwrap_or("No translation release metadata is available in this session."),
            )
            .size(scale * 12.0)
            .color(muted(app)),
        );
        col = col.push(text("No translation is selected or installed.").size(scale * 12.0));
        return col.into();
    };

    col = col.push(text(&model.section_title).size(scale * 17.0));
    col = col.push(text(&model.unburger_label).size(scale * 14.0));
    col = col.push(
        text(format!(
            "Author: {} · Required language: {}",
            model.author, model.required_language
        ))
        .size(scale * 12.0)
        .color(muted(app)),
    );
    col = col.push(text(&model.language_explanation).size(scale * 12.0));
    col = col.push(text(&model.audio_recommendation).size(scale * 12.0));
    col = col.push(code_line(app, "repository", &model.repo_url));

    col = col.push(text("Selection").size(scale * 13.0).color(muted(app)));
    col = col.push(
        text(format!(
            "{}: {}",
            model.original_label, model.original_description
        ))
        .size(scale * 11.5)
        .color(muted(app)),
    );
    col = col.push(mode_button(
        app,
        format!(
            "{}: no files, no IPS, no language change",
            model.original_label
        ),
        matches!(&app.translation.selection, TranslationSelection::Original),
        Some(Message::TranslationSelected(TranslationSelection::Original)),
    ));
    col = col.push(mode_button(
        app,
        format!("{UNBURGER_MOD_NAME}: latest compatible release"),
        matches!(
            &app.translation.selection,
            TranslationSelection::LatestCompatible
        ),
        Some(Message::TranslationSelected(
            TranslationSelection::LatestCompatible,
        )),
    ));
    let first_choice = app
        .translation
        .choices()
        .first()
        .map(|choice| choice.version.clone());
    col = col.push(mode_button(
        app,
        format!("{UNBURGER_MOD_NAME}: specific release"),
        matches!(&app.translation.selection, TranslationSelection::Release(_)),
        first_choice.map(|tag| Message::TranslationSelected(TranslationSelection::Release(tag))),
    ));
    if app.translation.choices().is_empty() {
        col = col.push(
            text("No release metadata is loaded. Network discovery belongs to the setup service; set XC2_UNBURGER_RELEASES_JSON to a read-only snapshot.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
    }
    col = col.push(mode_button(
        app,
        format!("{UNBURGER_MOD_NAME}: local archive (validated by the provider)"),
        matches!(
            &app.translation.selection,
            TranslationSelection::LocalArchive(_)
        ),
        Some(Message::PickLocalArchive),
    ));
    col = col.push(
        row![
            text(
                app.translation
                    .local_archive
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "no local archive selected".into())
            )
            .size(scale * 11.5)
            .color(muted(app))
            .width(Fill),
            button(text("Choose archive…").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::PickLocalArchive),
        ]
        .spacing(scale * 6.0)
        .align_y(Alignment::Center),
    );

    if let Some(installed) = &model.installed {
        col = col.push(
            text(format!(
                "Installed: {} ({}; enabled: {})",
                installed.version, installed.release_tag, installed.enabled
            ))
            .size(scale * 12.0)
            .color(app.theme().palette().success),
        );
    }
    if let Some(error) = &model.error {
        col = col.push(error_text(app, error));
    }

    col = col.push(text("Voice subtitles").size(scale * 13.0).color(muted(app)));
    col = col.push(
        checkbox(app.voice.status.settings.subtitles)
            .style(theme::checkbox_style(app.tokens()))
            .label(UNBURGER_VOICE_NAME)
            .on_toggle(Message::VoiceToggle),
    );
    col = col.push(
        text(
            "Selected automatically with the Re-translation Mod; uncheck to keep the voice package unchanged. Installable independently with the original game.",
        )
        .size(scale * 11.0)
        .color(muted(app)),
    );
    col = col.push(
        text(format!(
            "Required game language: Japanese (configured automatically). Current: {}",
            app.request.language.as_deref().unwrap_or("auto")
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );

    if !model.choices.is_empty() {
        col = col.push(text("Releases").size(scale * 15.0));
        for choice in &model.choices {
            col = col.push(release_card(app, choice));
        }
    }

    card(app, &format!("{number}. Translation & Voice"), col.into())
}

fn release_card<'a>(app: &'a App, choice: &'a ReleaseChoiceView) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let compatibility = match choice.compatibility {
        CompatibilityView::Compatible => "compatible",
        CompatibilityView::Incompatible => "incompatible",
        CompatibilityView::RequiresValidation => "requires validation",
    };
    let mut body = Column::new().spacing(scale * 3.0);
    body = body.push(text(&choice.name).size(scale * 13.5));
    body = body.push(text(&choice.description).size(scale * 11.5));
    body = body.push(code_line(app, "version", &choice.version));
    body = body.push(code_line(app, "size", &format_size(choice.size)));
    body = body.push(code_line(app, "published", &choice.published_at));
    body = body.push(code_line(app, "asset", &choice.asset_name));
    body = body.push(code_line(app, "link", &choice.asset_url));
    if let Some(sha256) = &choice.sha256 {
        body = body.push(code_line(app, "sha256", sha256));
    }
    body = body.push(code_line(app, "compatibility", compatibility));
    if let Some(reason) = &choice.reason {
        body = body.push(list_text(app, reason));
    }
    body = body.push(text(&choice.changelog).size(scale * 11.0).color(muted(app)));
    body = body.push(
        button(text(format!("Use release {}", choice.version)).size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::ReleaseSelected(choice.version.clone())),
    );

    container(body)
        .width(Fill)
        .padding(scale * 10.0)
        .style(theme::subcard_style(app.tokens()))
        .into()
}

fn mode_button<'a>(
    app: &App,
    label: String,
    selected: bool,
    message: Option<Message>,
) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let control = button(text(label).size(scale * 12.5))
        .padding(Padding::from([scale * 6.0, scale * 10.0]))
        .width(Fill);
    let control = if selected {
        control.style(theme::primary_button(app.tokens()))
    } else {
        control.style(theme::secondary_button(app.tokens()))
    };
    control.on_press_maybe(message).into()
}

// ---------------------------------------------------------------------------------------------
// Config pages
// ---------------------------------------------------------------------------------------------

fn cpu_sched_card(app: &App) -> Element<'_, Message> {
    use launcher_core::sched::{SchedPolicy, SchedState};
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 7.0).width(Fill);
    let topology = &app.sched.topology;
    col = col.push(
        text(format!(
            "Detected {} online CPUs in {} physical cores. L3 cache groups: {}.",
            topology.online.len(),
            topology.physical_cores(),
            topology.l3_summary()
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );

    let mut choices = row![].spacing(scale * 8.0);
    for policy in SchedPolicy::ALL {
        let supported = app.sched.supports(policy);
        choices = choices.push(mode_button(
            app,
            policy.label().to_string(),
            app.sched.policy == policy,
            supported.then_some(Message::SchedPolicySelected(policy)),
        ));
    }
    col = col.push(choices);

    if let Some(reason) = app.sched.selection_reason() {
        col = col.push(
            text(format!(
                "Cache-rich and standard CCD selection is unavailable: {reason}."
            ))
            .size(scale * 10.8)
            .color(muted(app)),
        );
    }

    let preview = app.sched.effective_preview();
    let preview_line = match &preview.state {
        SchedState::Default if app.sched.console_cores_disabled => "Default scheduling is selected. The runtime console core model is disabled, so no guest pool is applied.".into(),
        SchedState::Default => match app.sched.override_reason() {
            Some(reason) => format!(
                "Default scheduling is selected. The explicit override ({reason}) remains in effect."
            ),
            None => "Default scheduling is selected: the runtime chooses its automatic pool and the launcher writes no mask.".into(),
        },
        SchedState::Mask {
            cpus,
            hex,
            group_bytes,
            ..
        } => format!(
            "At the next Play: host_cpus {hex} limits the guest scheduling pool to CPUs [{}] ({} logical CPUs, {} L3). The runtime's own affinity setting is unchanged.",
            cpus.to_list(),
            cpus.len(),
            launcher_core::sched::format_cache_size(*group_bytes)
        ),
        SchedState::Unsupported { reason } => format!(
            "Unavailable on this CPU: {reason}. Default scheduling will be used and Play reports the reason."
        ),
        SchedState::Overridden { reason } => {
            format!("The stored selection is not applied because {reason}.")
        }
    };
    col = col.push(text(preview_line).size(scale * 11.0).color(muted(app)));
    col = col.push(
        text("This changes only the pool applied to guest threads. The launcher, renderer and auxiliary workers keep their existing CPU access. It applies at the next Play; Setup, relinking and shader caches are not touched.")
            .size(scale * 10.8)
            .color(muted(app)),
    );
    col.into()
}

fn settings_page<'a>(
    app: &'a App,
    title: &str,
    description: &str,
    ids: &[&'a str],
) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 12.0).width(Fill);
    col = col.push(card(app, title, settings_source_card(app)));
    let filtered: Vec<&str> = ids
        .iter()
        .copied()
        .filter(|id| setting_matches_query(id, &app.settings_query))
        .collect();
    col = col.push(
        row![
            text_input(
                "Search settings (name, key or description)",
                &app.settings_query
            )
            .style(theme::input_style(app.tokens()))
            .on_input(Message::SettingsQueryChanged)
            .padding(Padding::from([scale * 5.0, scale * 8.0]))
            .width(Fill),
            text(format!("{}/{}", filtered.len(), ids.len()))
                .size(scale * 11.5)
                .color(muted(app)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    );
    if title == "Graphics" {
        col = col.push(card(app, "CPU scheduling", cpu_sched_card(app)));
    }
    let mut body = Column::new().spacing(scale * 8.0).width(Fill);
    for id in &filtered {
        body = body.push(setting_row(app, id));
    }
    if filtered.is_empty() {
        body = body.push(
            text("No setting matches that search.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    }
    if title == "Settings" {
        col = col.push(card(app, "Appearance", appearance_card(app)));
    }
    col = col.push(card(app, "Values", body.into()));
    if title == "Settings" {
        col = col.push(card(app, "Launcher interface language", locale_card(app)));
    }
    if title == "Graphics" {
        col = col.push(card(app, "Upscaling and anti-aliasing", upscaler_card(app)));
    }
    col = col.push(
        text(description.to_string())
            .size(scale * 12.0)
            .color(muted(app)),
    );
    col = col.push(settings_actions(app));
    col.into()
}

fn appearance_card(app: &App) -> Element<'_, Message> {
    let tokens = app.tokens();
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 7.0).width(Fill);
    col = col.push(
        text("Preview")
            .size(tokens.typography.label)
            .color(tokens.palette.text_muted),
    );
    col = col.push(theme_swatches(app));
    col = col.push(
        text(format!(
            "{} · {} · {}",
            tokens.game.label,
            if tokens.tone.is_dark() {
                "Dark"
            } else {
                "Light"
            },
            app.prefs.motion.label()
        ))
        .size(scale * 11.5)
        .color(tokens.palette.text_muted),
    );

    let rows = column![
        row![
            text("Game theme")
                .size(scale * 12.0)
                .width(Length::Fixed(scale * 180.0)),
            pick_list(
                GameThemeChoice::ALL.to_vec(),
                Some(app.prefs.game_theme),
                Message::GameThemeSelected
            )
            .style(theme::pick_list_style(tokens))
            .width(Length::Fixed(scale * 210.0)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
        text("Auto follows the game selected in the library. XB2, XB3 and XBX have separate surfaces and accents; the choice is view state and is not written to launcher.json.")
            .size(scale * 10.8)
            .color(tokens.palette.text_muted),
        row![
            text("Tone")
                .size(scale * 12.0)
                .width(Length::Fixed(scale * 180.0)),
            pick_list(
                ThemeChoice::ALL.to_vec(),
                Some(app.prefs.theme),
                Message::ThemeSelected
            )
            .style(theme::pick_list_style(tokens))
            .width(Length::Fixed(scale * 210.0)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
        row![
            text("Animation")
                .size(scale * 12.0)
                .width(Length::Fixed(scale * 180.0)),
            pick_list(
                MotionChoice::ALL.to_vec(),
                Some(app.prefs.motion),
                Message::MotionSelected
            )
            .style(theme::pick_list_style(tokens))
            .width(Length::Fixed(scale * 210.0)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    ]
    .spacing(scale * 6.0);
    col = col.push(rows);
    col = col.push(
        text("Animations are short state transitions plus a progress pulse that only runs while a worker is active. Reduced motion holds every control settled and stops the pulse; the shell never schedules an idle redraw.")
            .size(scale * 10.8)
            .color(tokens.palette.text_muted),
    );
    col.into()
}

fn upscaler_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let running = app
        .upscaler_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.running);
    let mut col = Column::new().spacing(scale * 6.0).width(Fill);

    if app.selected_backend == BackendId::NativeLinux {
        let components = &app.dlss_components;
        let failed = matches!(
            app.dlss_support,
            launcher_core::upscaler::DlssSupport::Unsupported { .. }
                | launcher_core::upscaler::DlssSupport::NotCompiled
                | launcher_core::upscaler::DlssSupport::MissingFiles { .. }
                | launcher_core::upscaler::DlssSupport::DriverFailure { .. }
        );
        col = col.push(
            text("DLSS · NVIDIA NGX (native Linux)")
                .size(scale * 12.5)
                .color(if failed {
                    app.theme().palette().danger
                } else {
                    muted(app)
                }),
        );
        col = col.push(
            text(format!(
                "{} ({})",
                app.dlss_support.label(),
                app.dlss_support.detail()
            ))
            .size(scale * 11.5)
            .color(if failed {
                app.theme().palette().danger
            } else {
                muted(app)
            }),
        );
        col = col.push(
            text("DLSS requires two NVIDIA components: the NGX Runtime and the NGX Build SDK. Both must be installed before DLSS can be enabled. After installation, rebuild the runtime to enable DLSS without recompiling the game code.")
                .size(scale * 11.0)
                .color(muted(app)),
        );

        let runtime_line = match &components.runtime {
            Some(path) => format!("NGX Runtime: present ({})", path.display()),
            None => "NGX Runtime: not installed".to_string(),
        };
        let sdk_line = match (&components.sdk_dir, components.sdk_ready) {
            (Some(dir), true) => format!("NGX Build SDK: present ({})", dir.display()),
            (Some(dir), false) => format!("NGX Build SDK: incomplete ({})", dir.display()),
            (None, _) => {
                "NGX Build SDK: not installed, and no cache directory is available".to_string()
            }
        };
        col = col.push(text(runtime_line).size(scale * 11.5).color(
            if components.runtime.is_some() {
                muted(app)
            } else {
                app.theme().palette().danger
            },
        ));
        col = col.push(
            text(sdk_line)
                .size(scale * 11.5)
                .color(if components.sdk_ready {
                    muted(app)
                } else {
                    app.theme().palette().danger
                }),
        );
        col = col.push(
            text(match components.build {
                launcher_core::upscaler::NgxBuildState::WithNgx => {
                    "Prepared runtime: built with NGX"
                }
                launcher_core::upscaler::NgxBuildState::WithoutNgx => {
                    "Prepared runtime: built without NGX"
                }
                launcher_core::upscaler::NgxBuildState::NotBuilt => {
                    "Prepared runtime: not built yet"
                }
            })
            .size(scale * 11.5)
            .color(muted(app)),
        );
        let rebuild_line = if components.rebuild_required {
            "Rebuild and relink: required".to_string()
        } else if !components.both_present() {
            "Rebuild and relink: required after both components are installed".to_string()
        } else if components.build == launcher_core::upscaler::NgxBuildState::NotBuilt {
            "Rebuild and relink: not required, Setup builds the runtime with NGX".to_string()
        } else {
            "Rebuild and relink: not required".to_string()
        };
        col = col.push(text(rebuild_line).size(scale * 11.5).color(
            if components.rebuild_required {
                app.theme().palette().danger
            } else {
                muted(app)
            },
        ));

        if !components.both_present() {
            col = col.push(
                button(text("Install DLSS").size(scale * 12.5))
                    .padding(scale * 7.0)
                    .style(theme::primary_button(app.tokens()))
                    .on_press_maybe((!running).then_some(Message::UpscalerInstallDlss)),
            );
            col = col.push(
                text("The installer fetches the official NVIDIA packages, verifies each pinned SHA-256 and skips a component that is already installed and matches. It does not recompile the game code.")
                    .size(scale * 11.0)
                    .color(muted(app)),
            );
        } else if components.rebuild_required {
            col = col.push(
                button(text("Rebuild runtime and relink").size(scale * 12.5))
                    .padding(scale * 7.0)
                    .style(theme::primary_button(app.tokens()))
                    .on_press_maybe(
                        (!running).then_some(Message::MaintenanceStart(MaintenanceScope::Game)),
                    ),
            );
            col = col.push(
                text("The NGX Build SDK is installed. Rebuild the runtime and relink the executable to enable native DLSS. Setup reuses the existing lift and shader cache.")
                    .size(scale * 11.0)
                    .color(muted(app)),
            );
        }
        col = col.push(
            text("Advanced: install one component at a time, or refresh the reported state.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
        col = col.push(
            row![
                button(text("Install NGX runtime only").size(scale * 12.0))
                    .padding(scale * 6.0)
                    .style(theme::secondary_button(app.tokens()))
                    .on_press_maybe((!running).then_some(Message::UpscalerStart(
                        launcher_core::upscaler::UpscalerKind::Ngx
                    ))),
                button(text("Install NGX build SDK only").size(scale * 12.0))
                    .padding(scale * 6.0)
                    .style(theme::secondary_button(app.tokens()))
                    .on_press_maybe((!running).then_some(Message::UpscalerStart(
                        launcher_core::upscaler::UpscalerKind::NgxSdk
                    ))),
                button(text("Refresh status").size(scale * 12.0))
                    .padding(scale * 6.0)
                    .style(theme::secondary_button(app.tokens()))
                    .on_press(Message::UpscalerRefresh),
            ]
            .spacing(scale * 6.0),
        );
        col = col.push(
            text("FSR 3.1 is built into the native runtime as embedded SPIR-V shaders. No download is needed, and the Windows FidelityFX DLLs do not apply here.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
    } else {
        col = col.push(
            text("DLSS and FSR for a Windows target (Proton or native Windows) use the Windows runtime libraries. The launcher downloads the official packages, verifies each SHA-256 and installs them under upscalers/.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
        for kind in [
            launcher_core::upscaler::UpscalerKind::Dlss,
            launcher_core::upscaler::UpscalerKind::Fsr,
        ] {
            let manifest = launcher_core::upscaler::manifest(kind);
            let label = match kind {
                launcher_core::upscaler::UpscalerKind::Dlss => "Download DLSS (Streamline)",
                launcher_core::upscaler::UpscalerKind::Fsr => "Download FSR (FidelityFX)",
                _ => unreachable!(),
            };
            col = col.push(
                row![
                    text(format!(
                        "{} {}: {} asset(s), {} bytes",
                        kind.as_str().to_uppercase(),
                        manifest.version,
                        manifest.assets.len(),
                        manifest.total_bytes
                    ))
                    .size(scale * 11.5)
                    .color(muted(app))
                    .width(Fill),
                    button(text(label).size(scale * 12.0))
                        .padding(scale * 6.0)
                        .style(theme::secondary_button(app.tokens()))
                        .on_press_maybe((!running).then_some(Message::UpscalerStart(kind))),
                ]
                .spacing(scale * 6.0)
                .align_y(Alignment::Center),
            );
        }
        col = col.push(
            text("Downloads need an explicit install root and are blocked while the game is running.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
    }

    if let Some(snapshot) = &app.upscaler_snapshot {
        col = col.push(
            progress_bar(0.0..=1.0, snapshot.fraction())
                .length(Fill)
                .girth(scale * 9.0)
                .style(theme::progress_style(app.tokens(), app.pulse())),
        );
        col = col.push(
            text(format!(
                "{}: {}",
                snapshot.progress_label(),
                snapshot.message
            ))
            .size(scale * 11.5)
            .color(if snapshot.error.is_some() {
                app.theme().palette().danger
            } else {
                muted(app)
            }),
        );
    }
    if running {
        col = col.push(
            button(text("Cancel download").size(scale * 12.0))
                .padding(scale * 6.0)
                .style(theme::secondary_button(app.tokens()))
                .on_press(Message::UpscalerCancel),
        );
    }
    col.into()
}

fn locale_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let codes = app.locale.codes();
    let mut col = Column::new().spacing(scale * 5.0);
    col = col.push(code_line(
        app,
        "locales",
        &app.install_root.join("locales").display().to_string(),
    ));
    col = col.push(
        text(format!(
            "{} pack(s) installed. Missing keys fall back to English.",
            app.locale.list().len()
        ))
        .size(scale * 11.5)
        .color(muted(app)),
    );
    col = col.push(
        row![
            text("Language").size(scale * 12.0),
            pick_list(
                codes,
                Some(app.locale.active().to_string()),
                Message::LocaleSelected
            )
            .style(theme::pick_list_style(app.tokens())),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    );
    for skipped in app.locale.skipped() {
        col = col.push(error_text(app, skipped));
    }
    col.into()
}

fn settings_source_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 3.0);
    col = col.push(code_line(
        app,
        "install root",
        &app.install_root.display().to_string(),
    ));
    let state = if app.settings.is_dirty() {
        "Unsaved changes"
    } else {
        "Saved"
    };
    col = col.push(
        text(format!(
            "nxrt.ini: {}   controls.ini: {}   launcher.json: {}   ({state})",
            if app.settings.snapshot.nxrt_exists {
                "present"
            } else {
                "missing"
            },
            if app.settings.snapshot.controls_exists {
                "present"
            } else {
                "missing"
            },
            if app.settings.snapshot.launcher_exists {
                "present"
            } else {
                "missing"
            },
        ))
        .size(scale * 11.5)
        .color(muted(app)),
    );
    if !app.install_root_explicit {
        col = col.push(error_text(
            app,
            "No explicit install root was selected; Save refuses to write. Set XC2_INSTALL_ROOT or use the folder picker.",
        ));
    }
    for error in &app.settings.snapshot.errors {
        col = col.push(error_text(app, error));
    }
    if let Some(error) = &app.settings.error {
        col = col.push(error_text(app, error));
    }
    if let Some(notice) = &app.settings.notice {
        col = col.push(
            text(notice.to_string())
                .size(scale * 11.5)
                .color(muted(app)),
        );
    }
    col.into()
}

fn settings_actions(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    row![
        button(text("Save settings").size(scale * 12.0))
            .on_press(Message::SettingsSave)
            .style(theme::primary_button(app.tokens())),
        button(text("Discard changes").size(scale * 12.0))
            .on_press_maybe(app.settings.is_dirty().then_some(Message::SettingsReset))
            .style(theme::secondary_button(app.tokens())),
    ]
    .spacing(scale * 8.0)
    .into()
}

fn setting_row<'a>(app: &'a App, id: &'a str) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let Some(def) = setting_def(id) else {
        return error_text(app, &format!("unknown setting definition {id}"));
    };
    let draft = app.settings.draft(id).to_string();
    let mut col = Column::new().spacing(scale * 3.0).width(Fill);
    col = col.push(
        row![
            text(def.name)
                .size(scale * 12.0)
                .width(Length::Fixed(scale * 270.0)),
            setting_control(app, id, &draft),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    );
    col = col.push(text(def.tooltip).size(scale * 10.8).color(muted(app)));
    col.into()
}

fn setting_control<'a>(app: &'a App, id: &'a str, draft: &str) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let Some(def) = setting_def(id) else {
        return space().into();
    };
    if def.latent {
        return text("Reference entry only; no launcher control")
            .size(scale * 11.0)
            .color(muted(app))
            .into();
    }
    if def.file == launcher_core::config::model::SettingFile::ControlsIni
        && !app.settings.controls_enabled()
    {
        return text("Disabled until controls.ini exists (start the game once).")
            .size(scale * 11.0)
            .color(muted(app))
            .into();
    }
    match def.kind {
        launcher_core::config::model::SettingKind::Toggle => {
            let on = def.toggle_checked(draft);
            row![
                checkbox(on)
                    .style(theme::checkbox_style(app.tokens()))
                    .on_toggle(move |value| {
                        Message::SettingChanged(def.id.to_string(), def.toggle_value(value).into())
                    }),
                text(if on { "On" } else { "Off" }).size(scale * 11.5),
            ]
            .spacing(scale * 6.0)
            .into()
        }
        launcher_core::config::model::SettingKind::Select => {
            let mut options: Vec<String> =
                def.options().iter().map(|value| (*value).into()).collect();
            if !options.iter().any(|value| value == draft) {
                options.insert(0, draft.to_string());
            }
            let labels: Vec<String> = options
                .iter()
                .map(|value| launcher_core::config::model::option_label(def.id, value))
                .collect();
            let selected = launcher_core::config::model::option_label(def.id, draft);
            let labels_for_pick = labels;
            let options_for_choice = options;
            let id = def.id.to_string();
            pick_list(labels_for_pick, Some(selected), move |label: String| {
                let value = crate::model::selected_option_value(&id, &options_for_choice, &label);
                Message::SettingChanged(id.clone(), value)
            })
            .style(theme::pick_list_style(app.tokens()))
            .text_size(scale * 11.5)
            .into()
        }
        _ => text_input("", draft)
            .style(theme::input_style(app.tokens()))
            .on_input(move |value| Message::SettingChanged(id.to_string(), value))
            .size(scale * 11.5)
            .width(Length::Fixed(scale * 300.0))
            .into(),
    }
}

fn config_section<'a>(app: &'a App, section: &str) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let entries: Vec<_> = app.config.section(section).collect();
    if entries.is_empty() {
        return text("No keys in this section (or nxrt.ini is missing).")
            .size(scale * 12.0)
            .color(muted(app))
            .into();
    }
    let mut col = Column::new().spacing(scale * 3.0);
    for entry in entries {
        col = col.push(
            row![
                text(&entry.key)
                    .size(scale * 12.0)
                    .width(Length::Fixed(scale * 190.0)),
                text(&entry.value).size(scale * 12.0),
            ]
            .spacing(scale * 6.0),
        );
    }
    col.into()
}

fn controls_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 12.0).width(Fill);
    col = col.push(settings_source_card(app));
    if app.settings.controls_enabled() {
        col = col.push(card(
            app,
            "controls.ini",
            column![
                setting_row(app, "settings.hdr_mode"),
                setting_row(app, "settings.audio_device"),
            ]
            .spacing(scale * 8.0)
            .into(),
        ));
    } else {
        col = col.push(card(
            app,
            "controls.ini boundary",
            column![
                text(launcher_core::config::writer::CONTROLS_MISSING).size(scale * 12.0),
                text("The launcher never creates controls.ini; the game writes it on its first start. Until then HDR and the audio device stay read-only.")
                    .size(scale * 11.5)
                    .color(muted(app)),
            ]
            .spacing(scale * 4.0)
            .into(),
        ));
    }
    col = col.push(card(
        app,
        "[input] (nxrt.ini)",
        config_section(app, "input"),
    ));
    col = col.push(settings_actions(app));
    col.into()
}

// ---------------------------------------------------------------------------------------------
// Voice / Mods / Compatibility / Updates / Diagnostics / About
// ---------------------------------------------------------------------------------------------

fn character_customization_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let page = &app.character_customization;
    let mut col = Column::new().spacing(scale * 12.0).width(Fill);
    col = col.push(card(app, "Characters", character_rows(app, page)));
    let mut description = "Each value is a percentage of the character's original game-defined appearance. At 100%, party characters return to the original DEF_PcList proportions even if the save carries a different value, and the Avatar row uses its creation values.".to_string();
    if let Some(source) = &page.source {
        description.push_str(&format!(" Names come from the effective {source}."));
    }
    description.push_str(
        " A party change applies live once the runtime has seen the model. An Avatar change applies at its next appearance update, and the runtime applies it only when the current Avatar is a compatible female model; a male or unsupported Avatar keeps its original appearance. A model the runtime cannot identify keeps its original appearance.",
    );
    col = col.push(text(description).size(scale * 12.0).color(muted(app)));
    col = col.push(character_actions(app));
    col.into()
}

fn character_actions(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    row![
        button(text("Save character settings").size(scale * 12.0))
            .on_press(Message::PerformAction("character.save"))
            .style(theme::primary_button(app.tokens())),
        button(text("Reset all to original").size(scale * 12.0))
            .on_press(Message::PerformAction("character.reset_all"))
            .style(theme::secondary_button(app.tokens())),
        button(text("Refresh character data").size(scale * 12.0))
            .on_press(Message::PerformAction("character.refresh"))
            .style(theme::secondary_button(app.tokens())),
    ]
    .spacing(scale * 8.0)
    .into()
}

fn character_rows<'a>(app: &'a App, page: &'a CharacterCustomizationPage) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let mut body = Column::new().spacing(scale * 8.0).width(Fill);
    if let Some(error) = &page.error {
        body = body.push(error_text(app, error));
    }
    if let Some(notice) = &page.notice {
        body = body.push(text(notice).size(scale * 11.5).color(muted(app)));
    }
    if !page.loaded {
        body = body.push(
            text("The character list is read when this page opens.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    } else if page.rows.is_empty() && page.error.is_none() {
        body = body.push(
            text("The effective data has no eligible character with a name.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    }
    for character in &page.rows {
        body = body.push(character_row(app, character));
    }
    body.into()
}

fn character_row<'a>(app: &'a App, character: &'a CharacterRow) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let pc_id = character.pc_id.get();
    let original = character.is_original();
    let mut control = Row::new()
        .spacing(scale * 8.0)
        .align_y(Alignment::Center)
        .width(Fill);
    control = control.push(
        text(&character.name)
            .size(scale * 12.0)
            .width(Length::Fixed(scale * 190.0)),
    );
    control = control.push(
        slider(
            CharacterCustomizationPage::RANGE,
            character.percent(),
            move |value| Message::CharacterBustChanged(pc_id, value),
        )
        .step(1u8)
        .default(CharacterCustomizationPage::ORIGINAL)
        .style(theme::slider_style(app.tokens()))
        .width(Fill),
    );
    control = control.push(
        text(format!("{}%", character.percent()))
            .size(scale * 12.0)
            .width(Length::Fixed(scale * 52.0))
            .align_x(Alignment::End),
    );
    control = control.push(
        text(if original { "Original" } else { "Custom" })
            .size(scale * 11.0)
            .color(if original {
                muted(app)
            } else {
                app.tokens().palette.accent
            })
            .width(Length::Fixed(scale * 58.0)),
    );
    control = control.push(
        button(text("Reset").size(scale * 11.5))
            .on_press_maybe((!original).then_some(Message::CharacterRowReset(pc_id)))
            .style(theme::secondary_button(app.tokens())),
    );
    control.into()
}

fn voice_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut content = Column::new().spacing(scale * 10.0);

    content = content.push(code_line(
        app,
        "voice_subtitles",
        &app.diagnostics.voice_path.display().to_string(),
    ));
    content = content.push(text(app.voice.summary()).size(scale * 13.0));
    content = content.push(
        text(format!(
            "Active pack: {} · [xc2] voice_lang = {}",
            app.voice.active_label(),
            app.voice.status.active_language
        ))
        .size(scale * 11.5)
        .color(muted(app)),
    );

    let installed = app
        .voice
        .status
        .packs
        .iter()
        .any(|pack| pack.stem.eq_ignore_ascii_case(UNBURGER_VOICE_STEM));
    let running = app
        .voice_download
        .as_ref()
        .is_some_and(|session| session.is_running());
    let mut official = Column::new().spacing(scale * 5.0).width(Fill);
    official = official.push(
        text(if installed {
            "Installed. This pack is independent of the Re-translation Mod and can be used with the original game."
        } else {
            "Not installed. Installing only adds a JSON pack and two nxrt.ini keys; it never touches the ExeFS and needs no recompile."
        })
        .size(scale * 11.5)
        .color(muted(app)),
    );
    official = official.push(code_line(app, "source", OFFICIAL_VOICE_URL));
    if let Some(snapshot) = &app.voice_download_snapshot {
        official = official.push(
            text(format!("Status: {}", snapshot.message))
                .size(scale * 11.5)
                .color(muted(app)),
        );
        if running {
            official = official.push(
                progress_bar(0.0..=1.0, snapshot.fraction())
                    .length(Fill)
                    .girth(scale * 8.0)
                    .style(theme::progress_style(app.tokens(), app.pulse())),
            );
            official = official.push(
                text(format!(
                    "{} / {} bytes",
                    snapshot.downloaded,
                    snapshot
                        .total
                        .map(|total| total.to_string())
                        .unwrap_or_else(|| "unknown".into())
                ))
                .size(scale * 11.0)
                .color(muted(app)),
            );
        }
        if let Some(sha) = &snapshot.sha256 {
            official = official.push(code_line(app, "sha256", sha));
        }
        if let Some(error) = &snapshot.error {
            official = official.push(error_text(app, error));
        }
    }
    let mut controls = Row::new().spacing(scale * 6.0);
    if running {
        controls = controls.push(
            button(text("Cancel download").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::VoiceOfficialDownloadCancel),
        );
    } else if app.voice.pending_download {
        controls = controls.push(
            button(text("Confirm replace").size(scale * 12.0))
                .style(theme::primary_button(app.tokens()))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::VoiceOfficialDownloadConfirm),
        );
        controls = controls.push(
            button(text("Cancel").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::VoiceOfficialDownloadCancel),
        );
    } else {
        controls = controls.push(
            button(
                text(if installed {
                    "Reinstall / update English voice subtitles"
                } else {
                    "Install English voice subtitles"
                })
                .size(scale * 12.0),
            )
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::VoiceOfficialDownload),
        );
    }
    official = official.push(controls);
    content = content.push(card(app, UNBURGER_VOICE_NAME, official.into()));
    content = content.push(
        text(
            "Packs are runtime-neutral JSON in the shared tree; replacing the launcher or a runtime artifact tree never moves them. Import accepts a .zip (packs at the root or under voice_subtitles/) or one .json.",
        )
        .size(scale * 11.5)
        .color(muted(app)),
    );

    if let Some(error) = &app.voice.error {
        content = content.push(error_text(app, error));
    }
    if let Some(notice) = &app.voice.notice {
        content = content.push(list_text(app, notice));
    }

    let mut row = Row::new().spacing(scale * 6.0).align_y(Alignment::Center);
    for (label, message) in [
        ("Refresh", Message::VoiceRefresh),
        ("Import ZIP/JSON…", Message::PickVoicePack),
    ] {
        row = row.push(
            button(text(label).size(scale * 12.5))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .style(theme::secondary_button(app.tokens()))
                .on_press(message),
        );
    }
    row = row.push(
        button(text("Open folder").size(scale * 12.5))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .style(theme::secondary_button(app.tokens())),
    );
    content = content.push(row);

    if let Some(path) = &app.voice.pending_import {
        let mut confirm = Row::new().spacing(scale * 6.0).align_y(Alignment::Center);
        confirm = confirm.push(
            text(format!(
                "{} already exists for a different pack.",
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.display().to_string())
            ))
            .size(scale * 12.0)
            .color(muted(app)),
        );
        confirm = confirm.push(
            button(text("Confirm replace").size(scale * 12.0))
                .style(theme::primary_button(app.tokens()))
                .on_press(Message::VoiceReplaceConfirm),
        );
        confirm = confirm.push(
            button(text("Cancel").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .on_press(Message::VoiceReplaceCancel),
        );
        content = content.push(confirm);
    }

    let mut settings = Column::new().spacing(scale * 7.0).width(Fill);
    settings = settings.push(
        checkbox(app.voice.status.settings.subtitles)
            .style(theme::checkbox_style(app.tokens()))
            .label("Party voice subtitles ([xc2] voice_subtitles)")
            .on_toggle(Message::VoiceToggle),
    );
    settings = settings.push(
        row![
            text("Density")
                .size(scale * 12.0)
                .width(Length::Fixed(scale * 150.0)),
            pick_list(
                VoiceDensity::ALL.to_vec(),
                Some(app.voice.status.settings.density),
                |density| Message::VoiceDensitySelected(density.as_str().to_string())
            )
            .style(theme::pick_list_style(app.tokens()))
            .width(Length::Fixed(scale * 150.0)),
            text("[xc2] voice_density: full, balanced, minimal")
                .size(scale * 11.0)
                .color(muted(app)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    );
    settings = settings.push(
        row![
            text("Language")
                .size(scale * 12.0)
                .width(Length::Fixed(scale * 150.0)),
            pick_list(
                app.voice.language_options(),
                Some(app.voice.status.active_language.clone()),
                Message::VoiceLanguageSelected
            )
            .style(theme::pick_list_style(app.tokens()))
            .width(Length::Fixed(scale * 220.0)),
            text("Base labels plus every installed stem")
                .size(scale * 11.0)
                .color(muted(app)),
        ]
        .spacing(scale * 8.0)
        .align_y(Alignment::Center),
    );
    settings = settings.push(
        text("Changes are written to nxrt.ini only when you change a control, and only with an explicit install root. Aliases zh_cn→zh_hans, zh_tw→zh_hant and jp→ja are reused from the settings registry.")
            .size(scale * 11.0)
            .color(muted(app)),
    );
    content = content.push(card(app, "Appearance and behaviour", settings.into()));

    if app.voice.status.packs.is_empty() {
        content = content.push(
            text("No .json packs under voice_subtitles/. Import a ZIP or a loose .json.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    } else {
        let mut list = Column::new().spacing(scale * 9.0);
        for pack in &app.voice.status.packs {
            list = list.push(voice_pack_row(app, pack));
        }
        content = content.push(card(app, "Installed packs", list.into()));
    }

    card(app, "Voice Subtitles", content.into())
}

fn voice_pack_row<'a>(app: &'a App, pack: &'a VoicePackInfo) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let mut row = Column::new().spacing(scale * 3.0).width(Fill);

    let active = if pack.active { " · ACTIVE" } else { "" };
    row = row.push(text(format!("{}{active}", pack.label())).size(scale * 13.0));
    row = row.push(text(pack.summary()).size(scale * 11.0).color(muted(app)));
    if let Some(error) = &pack.error {
        row = row.push(error_text(app, error));
    }

    let stem = pack.stem.clone();
    let delete_stem = pack.stem.clone();
    let mut controls = Row::new()
        .spacing(scale * 6.0)
        .align_y(Alignment::Center)
        .push(
            button(text("Activate").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 3.0, scale * 7.0]))
                .on_press_maybe(
                    (!pack.active && pack.valid).then_some(Message::VoiceActivate(stem)),
                ),
        );
    if app.voice.pending_delete.as_deref() == Some(pack.stem.as_str()) {
        controls = controls
            .push(
                button(text("Confirm delete").size(scale * 12.0))
                    .style(theme::danger_button(app.tokens()))
                    .padding(Padding::from([scale * 3.0, scale * 7.0]))
                    .on_press(Message::VoiceDeleteConfirm),
            )
            .push(
                button(text("Cancel").size(scale * 12.0))
                    .style(theme::secondary_button(app.tokens()))
                    .padding(Padding::from([scale * 3.0, scale * 7.0]))
                    .on_press(Message::VoiceDeleteCancel),
            );
    } else {
        controls = controls.push(
            button(text("Delete…").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 3.0, scale * 7.0]))
                .on_press(Message::VoiceDeleteRequest(delete_stem)),
        );
    }
    row = row.push(controls);
    row.into()
}

fn unburger_download_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let availability = app.unburger_download_availability();
    let mut body = Column::new().spacing(scale * 5.0).width(Fill);
    body = body.push(code_line(
        app,
        "selected translation",
        &app.translation.selection.label(),
    ));
    body = body.push(code_line(
        app,
        "active text",
        if app.translation.effective_translation_active() {
            "UNBURGER Re-translation Mod (enabled)"
        } else {
            "Original game"
        },
    ));
    body = body.push(code_line(app, "update", &app.translation.update.status));
    if let Some(url) = &app.translation.update.notes_url {
        body = body.push(release_notes_link(app, url));
    }
    if let Some(error) = &app.translation.update.error {
        body = body.push(error_text(app, error));
    }
    let mut update_actions = Row::new().spacing(scale * 6.0).align_y(Alignment::Center);
    if app.translation.update.checking {
        update_actions = update_actions.push(
            text("Checking for a newer compatible release…")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    } else {
        update_actions = update_actions.push(
            button(text("Check for updates").size(scale * 12.5))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .style(theme::secondary_button(app.tokens()))
                .on_press(Message::UnburgerCheckUpdate { manual: true }),
        );
        let update_button = button(text("Update now").size(scale * 12.5))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .style(theme::primary_button(app.tokens()));
        update_actions = update_actions.push(if app.translation.update.can_update {
            update_button.on_press(Message::UnburgerUpdate)
        } else {
            update_button
        });
        let force = &availability.force_update;
        let force_button = button(text("Force update").size(scale * 12.5))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .style(theme::secondary_button(app.tokens()));
        let force_button = if force.enabled && !app.unburger_force_confirm {
            force_button.on_press(Message::UnburgerForceUpdate)
        } else {
            force_button
        };
        let force_tip = force
            .reason
            .clone()
            .unwrap_or_else(|| UNBURGER_FORCE_TOOLTIP.to_string());
        update_actions = update_actions.push(tooltip(
            force_button,
            text(force_tip).size(scale * 11.0),
            iced::widget::tooltip::Position::Top,
        ));
    }
    body = body.push(update_actions);
    if app.unburger_force_confirm {
        body = body.push(
            text(
                "Force update will replace the pinned or custom UNBURGER install with the latest compatible official release.",
            )
            .size(scale * 12.0)
            .color(app.tokens().palette.warning),
        );
        body = body.push(
            Row::new()
                .spacing(scale * 6.0)
                .align_y(Alignment::Center)
                .push(
                    button(text("Confirm force update").size(scale * 12.5))
                        .padding(Padding::from([scale * 5.0, scale * 9.0]))
                        .style(theme::primary_button(app.tokens()))
                        .on_press(Message::UnburgerForceUpdateConfirm),
                )
                .push(
                    button(text("Cancel").size(scale * 12.5))
                        .padding(Padding::from([scale * 5.0, scale * 9.0]))
                        .style(theme::secondary_button(app.tokens()))
                        .on_press(Message::UnburgerForceUpdateCancel),
                ),
        );
    }
    if let Some(session) = &app.unburger_update_session {
        let snapshot = session.snapshot();
        if snapshot.state != launcher_unburger::UnburgerRunState::Idle {
            body = body.push(code_line(app, "update state", snapshot.state.as_str()));
            body = body.push(text(snapshot.message.clone()).size(scale * 12.0));
            if let Some(error) = &snapshot.error {
                body = body.push(error_text(app, error));
            }
        }
    }
    match &app.unburger_snapshot {
        None => {
            body = body.push(
                text(
                    "No UNBURGER Re-translation Mod install has run. Choose a release or local archive on Setup, then press Download and install.",
                )
                .size(scale * 12.0)
                .color(muted(app)),
            );
        }
        Some(snapshot) => {
            body = body.push(code_line(app, "state", snapshot.state.as_str()));
            if let Some(selected) = &snapshot.selected {
                body = body.push(code_line(app, "package", selected));
            }
            body = body.push(text(snapshot.message.clone()).size(scale * 12.0));
            if let Some(error) = &snapshot.error {
                body = body.push(error_text(app, error));
            }
            if let Some(outcome) = &snapshot.outcome {
                body = body.push(list_text(
                    app,
                    &format!(
                        "installed {} · {} module(s) changed · enabled: {}",
                        outcome.version,
                        outcome.changed_modules.len(),
                        outcome.enabled
                    ),
                ));
            }
        }
    }
    if !availability.install.enabled {
        if let Some(reason) = &availability.install.reason {
            let color = if app.install_root_explicit && app.network_allowed {
                muted(app)
            } else {
                app.tokens().palette.danger
            };
            body = body.push(text(reason.clone()).size(scale * 11.0).color(color));
        }
    }
    card(app, "UNBURGER Re-translation Mod download", body.into())
}

/// The whole row opens the release page in the default browser. The address wraps at glyph level so
/// a narrow window or a larger interface scale keeps it inside the card.
fn release_notes_link<'a>(app: &'a App, url: &'a str) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let content = Column::new()
        .spacing(scale * 1.0)
        .width(Fill)
        .push(text("Open release notes in browser").size(scale * 12.0))
        .push(
            text(url)
                .size(scale * 10.5)
                .color(muted(app))
                .wrapping(Wrapping::Glyph),
        );
    row![
        text("release notes")
            .size(scale * 11.5)
            .color(muted(app))
            .width(Length::Fixed(scale * 130.0)),
        button(content)
            .width(Fill)
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .style(theme::secondary_button(app.tokens()))
            .on_press(Message::OpenUnburgerNotes),
    ]
    .spacing(scale * 6.0)
    .align_y(Alignment::Center)
    .width(Fill)
    .into()
}

fn mods_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut content = Column::new().spacing(scale * 10.0);

    content = content.push(code_line(
        app,
        "mods",
        &app.diagnostics.mods_path.display().to_string(),
    ));
    content = content.push(text(app.mods.summary()).size(scale * 13.0));
    content = content.push(
        text(format!(
            "main Build ID: {} · retail target: {} · last m3 state: {}",
            if app.mods.snapshot.main_build_id.is_empty() {
                "not detected"
            } else {
                &app.mods.snapshot.main_build_id
            },
            if app.mods.snapshot.main_build_id_is_target() {
                "yes"
            } else {
                "NO: mods built for 3.0.1 may not match"
            },
            if app.mods.snapshot.m3.active {
                "active"
            } else {
                "not active / not run"
            }
        ))
        .size(scale * 11.5)
        .color(muted(app)),
    );

    if let Some(error) = &app.mods.error {
        content = content.push(error_text(app, error));
    }
    if let Some(notice) = &app.mods.notice {
        content = content.push(list_text(app, notice));
    }

    let mut pick_row = Row::new().spacing(scale * 6.0).align_y(Alignment::Center);
    for (label, message) in [
        ("Refresh", Message::ModRefresh),
        ("Import ZIP…", Message::PickModArchive),
        ("Import folder…", Message::PickModFolder),
        ("View log", Message::ModViewLog),
        ("Safe-mode plan", Message::ModSafeModePlay),
        ("Mark rebuild", Message::ModRebuildNow),
    ] {
        pick_row = pick_row.push(
            button(text(label).size(scale * 12.5))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .style(theme::secondary_button(app.tokens()))
                .on_press(message),
        );
    }
    content = content.push(pick_row);

    content = content.push(unburger_download_card(app));
    if app.selected_game == crate::model::GameKind::Xc2 {
        content = content.push(texture_packs_card(app));
    }

    if app.mods.snapshot.mods.is_empty() {
        content = content.push(
            text("No folders under mods/. Import a ZIP or folder to begin.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    } else {
        let mut list = Column::new().spacing(scale * 9.0);
        for item in &app.mods.snapshot.mods {
            list = list.push(mod_row(app, item));
        }
        content = content.push(card(app, "Installed mods", list.into()));
    }

    if let Some(log) = &app.mods.log {
        let mut body = Column::new().spacing(scale * 3.0);
        body = body.push(
            text(format!(
                "m3: active={} · applied {} · unmatched {} · pending {} module(s) · source {}",
                log.m3.active,
                log.m3.applied_sources.len(),
                log.m3.unmatched_sources.len(),
                log.m3.pending_modules.len(),
                if log.file.as_os_str().is_empty() {
                    "not found".to_string()
                } else {
                    log.file.display().to_string()
                }
            ))
            .size(scale * 11.5)
            .color(muted(app)),
        );
        if log.lines.is_empty() {
            body = body.push(
                text("No [mods] lines were found in the newest play log.")
                    .size(scale * 11.5)
                    .color(muted(app)),
            );
        } else {
            for line in &log.lines {
                body = body.push(text(line.clone()).size(scale * 10.5));
            }
        }
        if !log.setup_tail.is_empty() {
            body = body.push(text("setup.log tail").size(scale * 11.5).color(muted(app)));
            for line in log.setup_tail.iter().rev().take(20).rev() {
                body = body.push(text(line.clone()).size(scale * 10.5));
            }
        }
        content = content.push(card(
            app,
            "Mod log",
            scrollable(body)
                .style(theme::scrollable_style(app.tokens()))
                .height(Length::Fixed(scale * 240.0))
                .into(),
        ));
    }

    card(app, "Mods", content.into())
}

fn texture_packs_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let page = &app.texture_packs;
    let mut body = Column::new().spacing(scale * 5.0).width(Fill);
    body = body.push(code_line(
        app,
        "texture packs",
        &page.dir.display().to_string(),
    ));
    body = body.push(
        text(if page.enabled {
            "Texture replacement is enabled in [pbr] tex_override. The runtime scans this folder at the next game start; the in-game T3 checkbox can still toggle it live."
        } else {
            "Texture replacement is off by default. Enable Texture replacement (T3) in In-Game Features and save before starting the game; the folder is not read until then."
        })
        .size(scale * 11.5)
        .color(muted(app)),
    );
    body = body.push(
        row![
            button(text("Rescan texture packs").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 4.0, scale * 8.0]))
                .on_press(Message::TexturePacksRescan),
            button(text("Open folder").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 4.0, scale * 8.0]))
                .on_press(Message::TexturePacksOpenFolder),
        ]
        .spacing(scale * 6.0)
        .align_y(Alignment::Center),
    );
    if let Some(error) = &page.error {
        body = body.push(error_text(app, error));
    }
    if let Some(notice) = &page.notice {
        body = body.push(text(notice.clone()).size(scale * 11.0).color(muted(app)));
    }
    if !page.loaded {
        body = body.push(
            text("The pack folder is not scanned at launcher startup. Press Rescan texture packs to list packs, conflicts and loose files.")
                .size(scale * 11.5)
                .color(muted(app)),
        );
    } else if let Some(snapshot) = &page.snapshot {
        if !snapshot.exists {
            body = body.push(
                text(format!(
                    "{} does not exist yet. Create pack folders there and press Rescan texture packs.",
                    snapshot.root.display()
                ))
                .size(scale * 11.5)
                .color(muted(app)),
            );
        } else {
            if snapshot.order_error.is_some() {
                body = body.push(text(
                    "_order.json is malformed; unlisted packs fall back to pack.json until the next change rewrites it."
                ).size(scale * 11.0).color(muted(app)));
            }
            let mut list = Column::new().spacing(scale * 8.0).width(Fill);
            if snapshot.packs.is_empty() {
                list = list.push(
                    text("No pack folders found below this directory.")
                        .size(scale * 12.0)
                        .color(muted(app)),
                );
            }
            for pack in &snapshot.packs {
                list = list.push(texture_pack_row(app, pack));
            }
            if !snapshot.packs.is_empty() {
                body = body.push(card(
                    app,
                    "Texture packs, highest priority first",
                    list.into(),
                ));
            } else {
                body = body.push(list);
            }

            if !snapshot.conflicts.is_empty() {
                let mut conflicts = Column::new().spacing(scale * 4.0).width(Fill);
                for conflict in &snapshot.conflicts {
                    let others = conflict
                        .others
                        .iter()
                        .map(|item| format!("{}/{}", item.source, item.file))
                        .collect::<Vec<_>>()
                        .join(", ");
                    conflicts = conflicts.push(
                        text(format!(
                            "{}: {}/{} wins over {}",
                            conflict.hash, conflict.winner.source, conflict.winner.file, others
                        ))
                        .size(scale * 11.0),
                    );
                }
                body = body.push(card(app, "Texture conflicts", conflicts.into()));
            }

            if !snapshot.root_loose.is_empty() {
                let mut loose = Column::new().spacing(scale * 3.0).width(Fill);
                for file in &snapshot.root_loose {
                    let kind = if file.recognized {
                        if file.is_dds {
                            "DDS override"
                        } else {
                            "PNG override"
                        }
                    } else {
                        "ignored by the runtime"
                    };
                    loose = loose.push(
                        text(format!("{} · {} · {} bytes", file.name, kind, file.bytes))
                            .size(scale * 11.0),
                    );
                }
                body = body.push(card(
                    app,
                    "Root loose files (highest priority)",
                    loose.into(),
                ));
            }
            if snapshot.packs.is_empty() && snapshot.root_loose.is_empty() {
                body = body.push(
                    text("No pack folders or loose override files found.")
                        .size(scale * 11.5)
                        .color(muted(app)),
                );
            }
        }
    }
    card(app, "Texture packs (Xenoblade 2)", body.into())
}

fn texture_pack_row<'a>(
    app: &'a App,
    pack: &'a launcher_core::texture_packs::TexturePack,
) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let mut row = Column::new().spacing(scale * 3.0).width(Fill);
    let rank = match pack.rank {
        Some(rank) => format!("#{rank}"),
        None => "(disabled)".into(),
    };
    let title = if pack.version.is_empty() {
        format!("{} {} ({})", rank, pack.name, pack.folder)
    } else {
        format!("{} {} v{} ({})", rank, pack.name, pack.version, pack.folder)
    };
    row = row.push(text(title).size(scale * 12.5));
    let mut details = format!(
        "{} DDS · {} PNG · {} unique hash(es) · {} bytes · pack.json priority {}",
        pack.dds_count, pack.png_count, pack.unique_hashes, pack.bytes, pack.priority
    );
    if !pack.author.is_empty() {
        details.push_str(&format!(" · author {}", pack.author));
    }
    if !pack.map_res.is_empty() {
        details.push_str(&format!(" · map {}", pack.map_res));
    }
    row = row.push(text(details).size(scale * 11.0).color(muted(app)));
    if !pack.description.is_empty() {
        row = row.push(text(pack.description.clone()).size(scale * 11.0));
    }
    if let Some(error) = &pack.pack_json_error {
        row = row.push(error_text(app, &format!("pack.json: {error}")));
    } else if !pack.pack_json_present {
        row = row.push(
            text("No pack.json; folder name, priority 0 and enabled state are used.")
                .size(scale * 10.8)
                .color(muted(app)),
        );
    }
    if !pack.has_overrides() {
        row = row.push(
            text("No .dds or .png files with a 16-hex hash prefix were found.")
                .size(scale * 10.8)
                .color(muted(app)),
        );
    }
    if pack.order_listed && !pack.declared_enabled && pack.enabled {
        row = row.push(
            text("pack.json says disabled, but _order.json lists this pack and wins.")
                .size(scale * 10.8)
                .color(muted(app)),
        );
    }
    let toggle_folder = pack.folder.clone();
    let up_folder = pack.folder.clone();
    let down_folder = pack.folder.clone();
    let mut controls = Row::new()
        .spacing(scale * 6.0)
        .align_y(Alignment::Center)
        .push(
            checkbox(pack.enabled)
                .style(theme::checkbox_style(app.tokens()))
                .label("Enabled")
                .on_toggle(move |value| Message::TexturePackToggle(toggle_folder.clone(), value)),
        );
    controls = controls.push(
        button(text("Up").size(scale * 12.0))
            .style(theme::secondary_button(app.tokens()))
            .padding(Padding::from([scale * 3.0, scale * 7.0]))
            .on_press_maybe(
                (pack.enabled && pack.rank != Some(1))
                    .then_some(Message::TexturePackMove(up_folder, true)),
            ),
    );
    let enabled_count = app
        .texture_packs
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.enabled_count())
        .unwrap_or(0);
    let at_bottom = pack.rank == Some(enabled_count);
    controls = controls.push(
        button(text("Down").size(scale * 12.0))
            .style(theme::secondary_button(app.tokens()))
            .padding(Padding::from([scale * 3.0, scale * 7.0]))
            .on_press_maybe(
                (pack.enabled && !at_bottom)
                    .then_some(Message::TexturePackMove(down_folder, false)),
            ),
    );
    row = row.push(controls);
    container(row)
        .padding(Padding::from([scale * 7.0, scale * 9.0]))
        .style(theme::subcard_style(app.tokens()))
        .width(Fill)
        .into()
}

fn mod_row<'a>(app: &'a App, item: &'a ModItem) -> Element<'a, Message> {
    let scale = app.prefs.scale;
    let mut row = Column::new().spacing(scale * 3.0);

    let title = if item.version.is_empty() {
        format!("#{} {}", item.rank, item.name)
    } else {
        format!("#{} {} v{}", item.rank, item.name, item.version)
    };
    row = row.push(text(title).size(scale * 13.0));

    let kinds = item
        .kinds
        .iter()
        .map(|kind| kind.label())
        .collect::<Vec<_>>()
        .join(" + ");
    row = row.push(
        text(format!(
            "{} · {} · {} ({})",
            item.folder,
            kinds,
            item.health.label(),
            item.health_reason
        ))
        .size(scale * 11.0)
        .color(muted(app)),
    );

    if item.pending_rebuild {
        row = row.push(
            text("Code patch pending: run Setup to relink.")
                .size(scale * 11.0)
                .color(muted(app)),
        );
    }
    if let Some(error) = &item.bdat_error {
        row = row.push(error_text(app, &format!("Data rejected: {error}")));
    }
    if let Some(error) = &item.meta_error {
        row = row.push(error_text(app, error));
    }
    if item.caps.unmatched_patches > 0 {
        row = row.push(
            text(format!(
                "{} patch(es) target a different Build ID and are not applied.",
                item.caps.unmatched_patches
            ))
            .size(scale * 11.0)
            .color(muted(app)),
        );
    }
    if item.conflict_count > 0 {
        let detail = item
            .conflicts
            .iter()
            .map(|conflict| format!("{} {} ({})", conflict.role, conflict.path, conflict.peer))
            .collect::<Vec<_>>()
            .join("; ");
        row = row.push(
            text(format!("{} conflict(s): {detail}", item.conflict_count))
                .size(scale * 11.0)
                .color(muted(app)),
        );
    }

    let toggle_name = item.folder.clone();
    let up_name = item.folder.clone();
    let down_name = item.folder.clone();
    let open_name = item.folder.clone();
    let delete_name = item.folder.clone();
    let mut controls = Row::new()
        .spacing(scale * 6.0)
        .align_y(Alignment::Center)
        .push(
            checkbox(item.enabled)
                .style(theme::checkbox_style(app.tokens()))
                .label("Enabled")
                .on_toggle(move |value| Message::ModToggle(toggle_name.clone(), value)),
        )
        .push(
            button(text("Up").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 3.0, scale * 7.0]))
                .on_press(Message::ModMove(up_name, true)),
        )
        .push(
            button(text("Down").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 3.0, scale * 7.0]))
                .on_press(Message::ModMove(down_name, false)),
        )
        .push(
            button(text("Open folder").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 3.0, scale * 7.0]))
                .on_press(Message::ModOpenFolder(open_name)),
        );
    if app.mods.pending_delete.as_deref() == Some(item.folder.as_str()) {
        controls = controls
            .push(
                button(text("Confirm delete").size(scale * 12.0))
                    .style(theme::danger_button(app.tokens()))
                    .padding(Padding::from([scale * 3.0, scale * 7.0]))
                    .on_press(Message::ModDeleteConfirm),
            )
            .push(
                button(text("Cancel").size(scale * 12.0))
                    .style(theme::secondary_button(app.tokens()))
                    .padding(Padding::from([scale * 3.0, scale * 7.0]))
                    .on_press(Message::ModDeleteCancel),
            );
    } else {
        controls = controls.push(
            button(text("Delete").size(scale * 12.0))
                .style(theme::secondary_button(app.tokens()))
                .padding(Padding::from([scale * 3.0, scale * 7.0]))
                .on_press(Message::ModDeleteRequest(delete_name)),
        );
    }
    row = row.push(controls);

    for option in &item.options {
        match option.kind {
            OptionKind::Toggle => {
                let name = item.folder.clone();
                let key = option.key.clone();
                row = row.push(
                    checkbox(option.value == "true")
                        .style(theme::checkbox_style(app.tokens()))
                        .label(option.label.clone())
                        .on_toggle(move |value| {
                            Message::ModOptionSet(
                                name.clone(),
                                key.clone(),
                                if value { "true" } else { "false" }.to_string(),
                            )
                        }),
                );
            }
            OptionKind::Select => {
                let choices: Vec<String> = option
                    .choices
                    .iter()
                    .map(|choice| choice.id.clone())
                    .collect();
                let name = item.folder.clone();
                let key = option.key.clone();
                let mut line = Row::new().spacing(scale * 6.0).align_y(Alignment::Center);
                line = line.push(text(option.label.clone()).size(scale * 11.5));
                line = line.push(
                    pick_list(choices, Some(option.value.clone()), move |value| {
                        Message::ModOptionSet(name.clone(), key.clone(), value)
                    })
                    .style(theme::pick_list_style(app.tokens())),
                );
                row = row.push(line);
            }
        }
    }

    for cheat in &item.cheats {
        let name = item.folder.clone();
        let title = cheat.title.clone();
        row = row.push(
            checkbox(cheat.enabled)
                .style(theme::checkbox_style(app.tokens()))
                .label(format!("{} ({})", cheat.title, cheat.kind.as_str()))
                .on_toggle(move |value| Message::ModCheatSet(name.clone(), title.clone(), value)),
        );
    }

    container(row)
        .padding(Padding::from([scale * 7.0, scale * 9.0]))
        .style(theme::subcard_style(app.tokens()))
        .width(Fill)
        .into()
}

fn compatibility_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let native = matches!(
        app.selected_backend,
        BackendId::NativeLinux | BackendId::NativeWindows
    );
    let mut facts = Column::new().spacing(scale * 4.0);
    facts = facts.push(code_line(
        app,
        "game version",
        &app.compatibility.game_version,
    ));
    facts = facts.push(code_line(
        app,
        "main Build ID",
        if app.compatibility.main_build_id.is_empty() {
            "not read (run ingest first)"
        } else {
            &app.compatibility.main_build_id
        },
    ));
    facts = facts.push(code_line(
        app,
        "patched ExeFS",
        app.compatibility
            .patched_exefs_sha256
            .as_deref()
            .unwrap_or("not recorded"),
    ));
    // The selected backend and its compile target are the same state used by Setup, Play and
    // Overview. Proton facts are shown only when Proton is the selected execution path.
    facts = facts.push(code_line(
        app,
        "selected backend",
        &app.selected_backend.to_string(),
    ));
    facts = facts.push(code_line(
        app,
        "compile target",
        app.setup_dispatch().build_target,
    ));
    if !native {
        facts = facts.push(code_line(
            app,
            "managed Proton",
            &app.proton.managed_root.display().to_string(),
        ));
        facts = facts.push(code_line(
            app,
            "active version",
            app.proton.active.as_deref().unwrap_or("none installed"),
        ));
        facts = facts.push(code_line(
            app,
            "update policy",
            &app.proton.policy_summary(),
        ));
    }

    let mut versions = Column::new().spacing(scale * 5.0);
    if app.proton.versions.is_empty() {
        versions = versions.push(
            text("No managed GE-Proton version is recorded in the manifest.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    }
    for runner in &app.proton.versions {
        let marker = if runner.active {
            " (active)"
        } else if runner.previous {
            " (rollback target)"
        } else {
            ""
        };
        versions = versions.push(text(format!("{}{}", runner.version, marker)).size(scale * 12.5));
        let sha = runner.sha512.chars().take(20).collect::<String>();
        versions = versions.push(list_text(
            app,
            &format!(
                "SHA-512 {sha}… • {} bytes • {} • {}",
                runner.size, runner.installed_at, runner.source
            ),
        ));
        versions = versions.push(list_text(app, &runner.url));
        if let Some(notes) = &runner.release_notes {
            let preview = notes.lines().next().unwrap_or(notes);
            versions = versions.push(list_text(app, preview));
        }
    }
    if let Some(previous) = &app.proton.previous {
        versions = versions.push(list_text(app, &format!("rollback available: {previous}")));
    }

    let mut external = Column::new().spacing(scale * 4.0);
    if app.proton.external.is_empty() {
        external = external.push(
            text("No external Proton build was discovered.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    }
    for runner in &app.proton.external {
        external = external.push(list_text(
            app,
            &format!(
                "{} {} • {} • {} (read-only)",
                runner.flavor,
                runner.version,
                runner.path.display(),
                runner.source
            ),
        ));
    }

    let mut errors = Column::new().spacing(scale * 3.0);
    for error in &app.proton.errors {
        errors = errors.push(error_text(app, error));
    }
    let errors_card =
        (!app.proton.errors.is_empty()).then(|| card(app, "Proton manifest errors", errors.into()));

    let download = proton_download_card(app);
    let effective = effective_compat_card(app);

    let mut page = column![card(app, "Compatibility facts", facts.into())]
        .spacing(scale * 12.0)
        .width(Fill);
    // The capability report and the readiness checks are the same values Play and Setup use.
    // They replace the old native-link probe, which described a link path the native ELF target
    // does not use and failed a completed install on the obsolete Windows lift manifest.
    page = page.push(backend_capability_card(app));
    page = page.push(compatibility_readiness_card(app));
    if native {
        // Native backends do not use a Proton/UMU runner, prefix or GE-Proton version.
        page = page.push(card(
            app,
            "Proton / UMU",
            text("The selected native backend does not use Proton, UMU, GE-Proton or a Wine prefix. Those sections are hidden.")
                .size(scale * 12.0)
                .color(muted(app))
                .into(),
        ));
    } else {
        page = page.push(effective);
        page = page.push(download);
        page = page.push(card(app, "Managed GE-Proton versions", versions.into()));
        page = page.push(card(app, "External Proton (read-only)", external.into()));
        if let Some(card) = errors_card {
            page = page.push(card);
        }
        // The Windows target still links `xc2_boot.exe` with the host Zig adapter, so this
        // capability appears only in that context.
        page = page.push(card(
            app,
            "Windows link toolchain (host Zig)",
            native_link_card(app),
        ));
    }
    page.into()
}

/// The selected backend's own capability report, formatted exactly as Play shows it. A missing
/// report is reported as such instead of being replaced with a guess.
fn backend_capability_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut col = Column::new().spacing(scale * 4.0);
    match &app.backend.capability {
        Some(capability) => {
            col = col.push(
                text(format!(
                    "{} capability: {}",
                    capability.backend,
                    if capability.available {
                        "available"
                    } else {
                        "unavailable"
                    }
                ))
                .size(scale * 12.5),
            );
            if let Some(reason) = &capability.reason {
                col = col.push(error_text(app, reason));
            }
            for detail in &capability.details {
                col = col.push(list_text(app, detail));
            }
        }
        None => {
            col = col.push(
                text(format!("{} capability: no report", app.selected_backend)).size(scale * 12.5),
            );
            if let Some(reason) = &app.backend.selection_error {
                col = col.push(error_text(app, reason));
            }
        }
    }
    card(app, "Execution backend capability", col.into())
}

/// The authoritative installation readiness, one row per check in contract order. This is the
/// same list Overview, Play and Setup read, so a real missing artifact still fails here.
fn compatibility_readiness_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut body = Column::new().spacing(scale * 4.0);
    for check in &app.readiness.checks {
        body = body.push(
            row![
                badge(app, if check.ok { "PASS" } else { "NEEDS" }, check.ok),
                text(check.label.clone()).size(scale * 11.5),
                text(check.detail.clone())
                    .size(scale * 11.0)
                    .color(muted(app)),
            ]
            .spacing(scale * 6.0)
            .align_y(Alignment::Center),
        );
    }
    card(app, "Install readiness (Play, Setup)", body.into())
}

/// The one resolved compatibility configuration, shown read-only. Play, Setup, the headless
/// prefill and safe mode all use exactly these values; the prefix is per install.
fn effective_compat_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut body = Column::new().spacing(scale * 4.0).width(Fill);
    let rows = crate::model::compat_display_rows(app.compat.as_ref());
    if rows.is_empty() {
        body = body.push(
            text("No compatibility layer is available. Set up a managed GE-Proton runner; Setup and Play stay disabled with this reason.")
                .size(scale * 12.0)
                .color(muted(app)),
        );
    } else {
        for (label, value) in rows {
            body = body.push(code_line(app, &label, &value));
        }
        if let Some(compat) = &app.compat {
            for detail in &compat.details {
                body = body.push(list_text(app, detail));
            }
        }
    }
    card(
        app,
        "Effective compatibility (Play, Setup, prefill)",
        body.into(),
    )
}

fn proton_download_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let availability = app.proton_download_availability();
    let mut body = Column::new().spacing(scale * 5.0).width(Fill);
    match &app.proton_snapshot {
        None => {
            body = body.push(
                text("No GE-Proton catalog has been fetched. Press Discover in the Actions card.")
                    .size(scale * 12.0)
                    .color(muted(app)),
            );
        }
        Some(snapshot) => {
            body = body.push(code_line(app, "state", &snapshot.progress_label()));
            body = body.push(
                progress_bar(0.0..=1.0, snapshot.fraction())
                    .length(Fill)
                    .girth(scale * 10.0)
                    .style(theme::progress_style(app.tokens(), app.pulse())),
            );
            body = body.push(text(snapshot.message.clone()).size(scale * 12.0));
            if let Some(error) = &snapshot.error {
                body = body.push(error_text(app, error));
            }
            if snapshot.releases.is_empty() {
                body = body.push(
                    text("No stable release with the official archive + SHA-512 pair is listed.")
                        .size(scale * 11.5)
                        .color(muted(app)),
                );
            } else {
                let mut list = Column::new().spacing(scale * 4.0).width(Fill);
                for release in &snapshot.releases {
                    let selected = snapshot.selected_version.as_deref() == Some(release.version());
                    let heading = if selected {
                        format!("{} · selected", release.display_name())
                    } else {
                        release.display_name()
                    };
                    let size = release
                        .selected_asset()
                        .ok()
                        .map(|asset| format_size(asset.archive.size));
                    let mut line = Row::new()
                        .spacing(scale * 8.0)
                        .align_y(Alignment::Center)
                        .push(
                            button(text(heading).size(scale * 12.0))
                                .padding(Padding::from([scale * 4.0, scale * 8.0]))
                                .on_press_maybe((!snapshot.running).then(|| {
                                    Message::ProtonReleaseSelected(release.version().to_string())
                                })),
                        );
                    if let Some(size) = size {
                        line = line.push(text(size).size(scale * 11.0).color(muted(app)));
                    }
                    list = list.push(line);
                }
                body = body.push(list);
            }
        }
    }
    if !availability.install.enabled {
        if let Some(reason) = &availability.install.reason {
            let color = if app.install_root_explicit && app.network_allowed {
                muted(app)
            } else {
                app.tokens().palette.danger
            };
            body = body.push(text(reason.clone()).size(scale * 11.0).color(color));
        }
    }
    card(app, "Managed GE-Proton download", body.into())
}

fn launcher_release_card(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let page = &app.launcher_release;
    let busy = app.launcher_release_running();
    let game_running = app.restart_blockers().game_running;
    let can_check = page.can_check(busy);
    let can_install = page.can_install(busy, game_running);
    let can_rollback = page.can_rollback(busy, game_running);

    let mut body = Column::new().spacing(scale * 4.0).width(Fill);
    body = body.push(code_line(app, "mode", page.snapshot.mode.label()));
    body = body.push(code_line(app, "installed", page.installed_version()));
    body = body.push(code_line(app, "available", page.available_label()));
    body = body.push(code_line(
        app,
        "selected",
        page.selected_version().unwrap_or("none"),
    ));
    body = body.push(code_line(
        app,
        "update source",
        if page.snapshot.endpoint_configured {
            "GitHub Releases or override"
        } else {
            "not configured"
        },
    ));
    body = body.push(code_line(app, "state", &page.progress_label()));
    body = body.push(
        progress_bar(0.0..=1.0, page.snapshot.fraction())
            .length(Fill)
            .girth(scale * 10.0)
            .style(theme::progress_style(app.tokens(), app.pulse())),
    );
    body = body.push(text(page.snapshot.message.clone()).size(scale * 12.0));
    if let Some(error) = &page.snapshot.error {
        body = body.push(
            text(error.clone())
                .size(scale * 11.5)
                .color(app.tokens().palette.danger),
        );
    }
    if let Some(instructions) = page.manual_instructions() {
        body = body.push(
            text(instructions)
                .size(scale * 11.5)
                .color(app.tokens().palette.warning),
        );
    }
    if game_running && page.snapshot.endpoint_configured && page.manual_instructions().is_none() {
        body = body.push(
            text("A launcher update is blocked while the game is running.")
                .size(scale * 11.5)
                .color(app.tokens().palette.warning),
        );
    }

    let mut controls = row![
        button(text("Check launcher updates").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(can_check.then_some(Message::LauncherReleaseCheck)),
        button(text("Install launcher update").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(can_install.then_some(Message::LauncherReleaseInstall)),
        button(text("Cancel").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(busy.then_some(Message::LauncherReleaseCancel)),
        button(text("Roll back launcher").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press_maybe(can_rollback.then_some(Message::LauncherReleaseRollback)),
    ]
    .spacing(scale * 8.0);
    if page.manual_instructions().is_some() {
        controls = controls.push(
            button(text("Download official release").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press(Message::LauncherReleaseOpenDownload),
        );
    }
    body = body.push(controls);

    let mut releases = Column::new().spacing(scale * 6.0).width(Fill);
    if page.snapshot.releases.is_empty() {
        if page.snapshot.endpoint_configured {
            releases = releases.push(
                text("No launcher release list yet. Press Check launcher updates.")
                    .size(scale * 11.5)
                    .color(muted(app)),
            );
        }
    } else {
        for release in &page.snapshot.releases {
            let installed = page.installed_version() == release.version;
            let selected = page.selected_version() == Some(release.version.as_str());
            let heading = if installed {
                format!("{} · installed", release.version)
            } else if selected {
                format!("{} · selected", release.version)
            } else {
                release.version.clone()
            };
            let mut line = Row::new()
                .spacing(scale * 8.0)
                .align_y(Alignment::Center)
                .push(
                    button(text(heading).size(scale * 12.0))
                        .padding(Padding::from([scale * 4.0, scale * 8.0]))
                        .on_press_maybe(
                            (!installed && !busy && page.snapshot.endpoint_configured)
                                .then(|| Message::LauncherReleaseSelected(release.version.clone())),
                        ),
                )
                .push(
                    text(
                        release
                            .published_at
                            .clone()
                            .unwrap_or_else(|| "unknown date".into()),
                    )
                    .size(scale * 11.0)
                    .color(muted(app)),
                );
            if let Some(size) = release.appimage.size {
                line = line.push(text(format_size(size)).size(scale * 11.0).color(muted(app)));
            }
            releases = releases.push(line);
            if selected && !release.notes.trim().is_empty() {
                releases = releases.push(
                    text(release.notes.clone())
                        .size(scale * 11.5)
                        .width(Fill)
                        .color(muted(app)),
                );
            }
        }
    }
    body = body.push(releases);
    body = body.push(
        text("A launcher update replaces only the launcher image. The previous image is kept for rollback, and an interrupted replacement is completed or restored on the next check. Game data, saves, configuration and mods are not changed.")
            .size(scale * 11.5)
            .color(muted(app)),
    );

    body.into()
}

fn updates_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;

    let mut restart_body = Column::new().spacing(scale * 4.0);
    restart_body = restart_body.push(
        text("A restart starts a new launcher image with the same arguments, environment and install root. The game and Setup must be idle.")
            .size(scale * 11.5)
            .color(muted(app)),
    );
    let restart_reason = app.restart_unavailable_reason();
    restart_body = restart_body.push(match &restart_reason {
        Some(reason) => text(reason.clone())
            .size(scale * 11.5)
            .color(app.tokens().palette.warning),
        None => text("Ready to restart.")
            .size(scale * 11.5)
            .color(muted(app)),
    });
    if app.restart_pending {
        restart_body = restart_body.push(
            text("Confirmation required: a second press starts the new process.")
                .size(scale * 12.0)
                .color(app.tokens().palette.warning),
        );
        restart_body = restart_body.push(
            row![
                button(text("Restart now").size(scale * 12.0))
                    .padding(Padding::from([scale * 5.0, scale * 9.0]))
                    .on_press(Message::UpdatesRestartConfirm),
                button(text("Cancel").size(scale * 12.0))
                    .padding(Padding::from([scale * 5.0, scale * 9.0]))
                    .on_press(Message::UpdatesRestartCancel),
            ]
            .spacing(scale * 8.0),
        );
    } else {
        restart_body = restart_body.push(
            button(text("Restart launcher…").size(scale * 12.0))
                .padding(Padding::from([scale * 5.0, scale * 9.0]))
                .on_press_maybe(
                    restart_reason
                        .is_none()
                        .then_some(Message::UpdatesRestartRequest),
                ),
        );
    }
    if let Some(notice) = &app.restart_notice {
        restart_body = restart_body.push(text(notice.clone()).size(scale * 11.5).color(muted(app)));
    }

    column![
        card(app, "Launcher release", launcher_release_card(app)),
        card(app, "Restart launcher", restart_body.into()),
    ]
    .spacing(scale * 12.0)
    .width(Fill)
    .into()
}

fn diagnostics_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let mut paths = Column::new().spacing(scale * 3.0);
    paths = paths.push(code_line(
        app,
        "install root",
        &app.diagnostics.install_root.display().to_string(),
    ));
    let exefs = launcher_core::backend::effective_exefs(&app.layout.shared.root);
    paths = paths.push(code_line(
        app,
        "effective exefs",
        &format!("{} ({})", exefs.path.display(), exefs.label()),
    ));
    paths = paths.push(code_line(
        app,
        "session logs",
        &app.diagnostics.session_logs.display().to_string(),
    ));
    paths = paths.push(code_line(
        app,
        "platform logs",
        &app.diagnostics.platform_logs.display().to_string(),
    ));
    paths = paths.push(code_line(
        app,
        "setup log",
        &app.diagnostics.setup_log.display().to_string(),
    ));
    paths = paths.push(code_line(
        app,
        "next play log",
        &app.diagnostics.play_log.display().to_string(),
    ));
    paths = paths.push(code_line(
        app,
        "next play stderr",
        &app.diagnostics.play_stderr.display().to_string(),
    ));
    paths = paths.push(code_line(
        app,
        "nxrt.ini",
        &app.diagnostics.config_path.display().to_string(),
    ));
    paths = paths.push(code_line(
        app,
        "backend",
        &app.diagnostics.backend.to_string(),
    ));
    // The GUI reports which renderer this build uses; wgpu picks its Vulkan/EGL
    // adapter at startup and iced falls back to tiny-skia only if that adapter cannot be created.
    paths = paths.push(code_line(app, "renderer", about_facts().renderer));
    let mut content = Column::new().spacing(scale * 12.0).width(Fill);
    content = content.push(card(app, "Diagnostics paths", paths.into()));
    // The full game session card lives here so Play can stay a short list of controls. It reads
    // the same live snapshot the Play poll updates.
    content = content.push(card(app, "Game session", play_session_card(app)));

    for section in &app.diagnostics.report.sections {
        if !app.diagnostic_section_visible(section.id) {
            continue;
        }
        let mut body = Column::new().spacing(scale * 2.0);
        for line in &section.lines {
            body = body.push(
                text(line.clone())
                    .size(scale * 11.5)
                    .font(iced::Font::MONOSPACE)
                    .color(muted(app)),
            );
        }
        content = content.push(card(app, section.title, body.into()));
    }

    let controls = row![
        text_input("filter text…", &app.diagnostics.log_query)
            .style(theme::input_style(app.tokens()))
            .on_input(Message::DiagnosticsLogQuery)
            .width(Length::Fixed(scale * 300.0)),
        pick_list(
            LogLevelChoice::ALL.to_vec(),
            Some(app.diagnostics.log_level),
            Message::DiagnosticsLogLevel,
        )
        .style(theme::pick_list_style(app.tokens()))
        .width(Length::Fixed(scale * 150.0)),
        button(text("Refresh").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::DiagnosticsRefresh),
    ]
    .spacing(scale * 8.0)
    .align_y(Alignment::Center);
    let mut log_lines = Column::new().spacing(scale * 1.0);
    if app.diagnostics.log.lines.is_empty() {
        log_lines = log_lines.push(
            text(
                app.diagnostics
                    .log
                    .error
                    .clone()
                    .unwrap_or_else(|| "no log lines match the current filter".into()),
            )
            .size(scale * 11.0)
            .color(muted(app)),
        );
    }
    for line in &app.diagnostics.log.lines {
        log_lines = log_lines.push(
            text(line.clone())
                .size(scale * 10.5)
                .font(iced::Font::MONOSPACE)
                .color(muted(app)),
        );
    }
    let summary = format!(
        "{} line(s) scanned, {} shown{} · {}",
        app.diagnostics.log.total_lines,
        app.diagnostics.log.lines.len(),
        if app.diagnostics.log.truncated {
            " (tail)"
        } else {
            ""
        },
        app.diagnostics.log.path.display()
    );
    let log_body = column![
        controls,
        text(summary).size(scale * 11.0).color(muted(app)),
        container(scrollable(log_lines).style(theme::scrollable_style(app.tokens())))
            .height(Length::Fixed(scale * 260.0))
            .width(Fill),
    ]
    .spacing(scale * 7.0);
    content = content.push(card(app, "Log tail", log_body.into()));
    content.into()
}

fn about_page(app: &App) -> Element<'_, Message> {
    let scale = app.prefs.scale;
    let facts = about_facts();
    let mut body = Column::new().spacing(scale * 4.0);
    body = body.push(code_line(app, "version", facts.version));
    body = body.push(code_line(app, "license", facts.license));
    body = body.push(code_line(app, "renderer", facts.renderer));
    body = body.push(code_line(app, "upstream", &facts.upstream));
    body = body.push(code_line(app, "repository", facts.repository));
    body = body.push(code_line(app, "credits", facts.credits));
    body = body.push(code_line(app, "legal", facts.legal));
    body = body.push(
        text("Docs: docs/ARCHITECTURE.md (GUI shell).")
            .size(scale * 11.5)
            .color(muted(app)),
    );
    body = body.push(
        button(text("Copy repository link").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::PerformAction("about.copy_repo")),
    );
    body = body.push(
        button(text("Open reports folder").size(scale * 12.0))
            .padding(Padding::from([scale * 5.0, scale * 9.0]))
            .on_press(Message::OpenReportsDir),
    );
    card(app, "About this shell", body.into())
}

// ---------------------------------------------------------------------------------------------
// Shared visual helpers
// ---------------------------------------------------------------------------------------------

fn card<'a>(app: &App, title: &str, body: Element<'a, Message>) -> Element<'a, Message> {
    let tokens = app.tokens();
    container(
        column![text(title.to_string()).size(tokens.typography.title), body,]
            .spacing(tokens.spacing.md)
            .width(Fill),
    )
    .width(Fill)
    .padding(tokens.spacing.lg)
    .style(card_style_for(app))
    .into()
}

fn card_style_for(app: &App) -> impl Fn(&Theme) -> container::Style {
    theme::card_style(app.tokens())
}

fn muted(app: &App) -> Color {
    app.tokens().palette.text_muted
}

fn error_text<'a>(app: &App, value: &str) -> Element<'a, Message> {
    let tokens = app.tokens();
    container(
        text(value.to_string())
            .size(tokens.typography.body)
            .color(tokens.palette.danger)
            .wrapping(Wrapping::Word),
    )
    .width(Fill)
    .padding(Padding::from([tokens.spacing.xs, tokens.spacing.sm]))
    .style(theme::callout_style(tokens, StatusTone::Danger))
    .into()
}

fn warning_text<'a>(app: &App, value: &str) -> Element<'a, Message> {
    let tokens = app.tokens();
    container(
        text(value.to_string())
            .size(tokens.typography.body)
            .color(tokens.palette.warning)
            .wrapping(Wrapping::Word),
    )
    .width(Fill)
    .padding(Padding::from([tokens.spacing.xs, tokens.spacing.sm]))
    .style(theme::callout_style(tokens, StatusTone::Warning))
    .into()
}

fn list_text<'a>(app: &App, value: &str) -> Element<'a, Message> {
    text(format!("• {value}"))
        .size(app.prefs.scale * 11.5)
        .color(muted(app))
        .into()
}

// ---------------------------------------------------------------------------------------------
// Decorative honeycomb background
// ---------------------------------------------------------------------------------------------

/// The page background mesh. It fills the page viewport and is stacked underneath the content,
/// so it cannot intercept input or cover a control; it is part of the app background rather than
/// a standalone ornament. On the wgpu renderer the mesh is evaluated by a tiny fragment shader,
/// so no per-frame geometry is built; the pipeline and uniform buffer are created once and cached
/// by iced's primitive storage. The tiny-skia fallback keeps the plain gradient canvas.
#[cfg(feature = "wgpu")]
fn honeycomb<'a>(app: &App) -> Element<'a, Message> {
    use iced::widget::shader;

    let tokens = app.tokens();
    shader::Shader::new(honeycomb::Program::new(
        tokens.palette.accent,
        tokens.palette.accent_strong,
        tokens.game.detail,
        tokens.game.honeycomb,
        app.prefs.scale,
        tokens.tone.is_dark(),
    ))
    .width(Fill)
    .height(Fill)
    .into()
}

#[cfg(not(feature = "wgpu"))]
fn honeycomb<'a>(_app: &App) -> Element<'a, Message> {
    space().width(Fill).height(Fill).into()
}

#[cfg(feature = "wgpu")]
mod honeycomb {
    use std::borrow::Cow;

    use iced::widget::shader;
    use iced::widget::shader::{Pipeline, Primitive};
    use iced::{wgpu, Color, Rectangle};

    use crate::message::Message;
    use crate::theme;

    /// A cheap copy of the current skin. It is rebuilt on every view pass, but it only carries
    /// colours and static parameters; the GPU pipeline and mesh live in [`HoneycombPipeline`].
    #[derive(Debug, Clone, Copy)]
    pub struct Program {
        accent: Color,
        accent_strong: Color,
        detail: Color,
        skin: theme::HoneycombSkin,
        scale: f32,
        dark: bool,
    }

    impl Program {
        pub const fn new(
            accent: Color,
            accent_strong: Color,
            detail: Color,
            skin: theme::HoneycombSkin,
            scale: f32,
            dark: bool,
        ) -> Self {
            Self {
                accent,
                accent_strong,
                detail,
                skin,
                scale,
                dark,
            }
        }
    }

    impl shader::Program<Message> for Program {
        type State = ();
        type Primitive = HoneycombPrimitive;

        fn draw(
            &self,
            _state: &Self::State,
            _cursor: iced::mouse::Cursor,
            _bounds: Rectangle,
        ) -> Self::Primitive {
            HoneycombPrimitive {
                radius: self.skin.radius * self.scale,
                edge_fade: self.skin.edge_fade,
                accent: rgba(self.accent),
                accent_strong: rgba(self.accent_strong),
                detail: rgba(self.detail),
                params: [
                    self.skin.accent_alpha,
                    self.skin.detail_alpha,
                    f32::from(self.skin.detail_every),
                    if self.dark { 1.0 } else { 0.62 },
                ],
            }
        }
    }

    fn rgba(color: Color) -> [f32; 4] {
        [color.r, color.g, color.b, 1.0]
    }

    #[derive(Debug, Clone, Copy)]
    pub struct HoneycombPrimitive {
        radius: f32,
        edge_fade: f32,
        accent: [f32; 4],
        accent_strong: [f32; 4],
        detail: [f32; 4],
        params: [f32; 4],
    }

    impl Primitive for HoneycombPrimitive {
        type Pipeline = HoneycombPipeline;

        fn prepare(
            &self,
            pipeline: &mut Self::Pipeline,
            _device: &wgpu::Device,
            queue: &wgpu::Queue,
            bounds: &Rectangle,
            viewport: &shader::Viewport,
        ) {
            let scale = viewport.scale_factor();
            let mut bytes = Vec::with_capacity(80);
            push(&mut bytes, bounds.width * scale);
            push(&mut bytes, bounds.height * scale);
            push(&mut bytes, self.radius * scale);
            push(&mut bytes, self.edge_fade);
            for value in self.accent {
                push(&mut bytes, value);
            }
            for value in self.accent_strong {
                push(&mut bytes, value);
            }
            for value in self.detail {
                push(&mut bytes, value);
            }
            for value in self.params {
                push(&mut bytes, value);
            }
            queue.write_buffer(&pipeline.uniforms, 0, &bytes);
        }

        fn draw(&self, pipeline: &Self::Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
            render_pass.set_pipeline(&pipeline.pipeline);
            render_pass.set_bind_group(0, &pipeline.bind_group, &[]);
            render_pass.draw(0..3, 0..1);
            true
        }
    }

    fn push(bytes: &mut Vec<u8>, value: f32) {
        bytes.extend_from_slice(&value.to_ne_bytes());
    }

    #[derive(Debug)]
    pub struct HoneycombPipeline {
        pipeline: wgpu::RenderPipeline,
        bind_group: wgpu::BindGroup,
        uniforms: wgpu::Buffer,
    }

    impl Pipeline for HoneycombPipeline {
        fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("honeycomb shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
            });
            let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("honeycomb uniforms"),
                size: 80,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("honeycomb bind group layout"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    }],
                });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("honeycomb bind group"),
                layout: &bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniforms.as_entire_binding(),
                }],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("honeycomb pipeline layout"),
                bind_group_layouts: &[&bind_group_layout],
                push_constant_ranges: &[],
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("honeycomb pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            });
            Self {
                pipeline,
                bind_group,
                uniforms,
            }
        }
    }

    /// Thin, interconnected pointy-top hexagons with a radial fade toward the window edges.
    /// `resolution` and `radius` are physical pixels; the mesh is evaluated per pixel, so there
    /// is no vertex or path geometry to rebuild on an idle frame.
    const SHADER: &str = r#"
struct Uniforms {
    resolution: vec2<f32>,
    radius: f32,
    edge_fade: f32,
    accent: vec4<f32>,
    accent_strong: vec4<f32>,
    detail: vec4<f32>,
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0),
    );
    var out: VertexOutput;
    out.position = vec4<f32>(positions[index], 0.0, 1.0);
    out.uv = uvs[index];
    return out;
}

fn hex_dist(point: vec2<f32>) -> f32 {
    let p = abs(point);
    var c = dot(p, normalize(vec2<f32>(1.0, 1.73)));
    c = max(c, p.x);
    return c;
}

struct Hex {
    edge: f32,
    id: vec2<f32>,
};

fn hex_coords(uv: vec2<f32>) -> Hex {
    let r = vec2<f32>(1.0, 1.73);
    let half = r * 0.5;
    let a = (uv % r) - half;
    let b = ((uv - half) % r) - half;
    let gv = select(b, a, dot(a, a) < dot(b, b));
    return Hex(0.5 - hex_dist(gv), uv - gv);
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let uv = input.uv;
    let radius = max(uniforms.radius, 8.0);
    let p = uv * uniforms.resolution / (radius * 1.7320508);
    let hex = hex_coords(p);

    let aa = fwidth(hex.edge) * 1.25;
    let line = 1.0 - smoothstep(0.0, 0.026 + aa, abs(hex.edge));
    if (line <= 0.0) {
        return vec4<f32>(0.0);
    }

    let delta = (uv - vec2<f32>(0.5, 0.45)) * vec2<f32>(1.0, 1.15);
    let radial = clamp(1.0 - length(delta) * 1.6, 0.0, 1.0);
    let vertical = 0.55 + 0.45 * (1.0 - uv.y);
    let fade = clamp(0.18 + uniforms.edge_fade * radial * vertical, 0.0, 1.0);

    let cell = floor(hex.id + vec2<f32>(0.5, 0.5));
    let pick = i32(cell.x * 7.0 + cell.y * 13.0);
    let every = max(1, i32(uniforms.params.z));

    var color = uniforms.accent.rgb;
    var peak = uniforms.params.x;
    if (pick % 11 == 0) {
        color = uniforms.accent_strong.rgb;
        peak = uniforms.params.x * 1.25;
    }
    if (pick % every == 0) {
        color = uniforms.detail.rgb;
        peak = uniforms.params.y;
    }

    let alpha = clamp(peak * uniforms.params.w * fade * line * 0.85, 0.0, 0.06);
    return vec4<f32>(color, alpha);
}
"#;
}

/// A small appearance preview: surfaces plus the skin accent and metal detail.
fn theme_swatches<'a>(app: &App) -> Element<'a, Message> {
    let tokens = app.tokens();
    let scale = app.prefs.scale;
    let mut row = Row::new().spacing(scale * 4.0).align_y(Alignment::Center);
    for (color, border_color) in [
        (tokens.palette.background, tokens.palette.border),
        (tokens.palette.surface, tokens.palette.border),
        (tokens.palette.surface_alt, tokens.palette.border),
        (tokens.palette.surface_selected, tokens.palette.accent),
        (tokens.palette.accent, tokens.palette.accent_strong),
        (tokens.game.detail, tokens.game.detail),
    ] {
        row = row.push(
            container(space())
                .width(Length::Fixed(scale * 22.0))
                .height(Length::Fixed(scale * 16.0))
                .style(move |_| container::Style {
                    background: Some(color.into()),
                    border: Border {
                        color: border_color,
                        width: 1.0,
                        radius: tokens.radii.sm.into(),
                    },
                    ..container::Style::default()
                }),
        );
    }
    row.push(
        container(text("Aa").size(scale * 13.0).color(tokens.palette.text))
            .padding(Padding::from([scale * 2.0, scale * 6.0]))
            .style(theme::panel_style(tokens)),
    )
    .into()
}
