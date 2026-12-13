// SPDX-License-Identifier: GPL-3.0-or-later
//! Theme tokens, game skins and manual appearance preferences.
//!
//! Every colour, spacing step, corner radius and type size the shell renders comes from
//! [`ThemeTokens`]. The widget layer asks the resolved palette for a token instead of embedding a
//! literal, so a game skin (or a high-contrast light build) only changes this module.
//!
//! A small game-skin layer sits on top of the original tone tokens:
//!
//! * [`GameTheme`]: `XB2`, `XB3`, `XBX` and a neutral fallback. Each carries the full semantic
//!   surface palette plus a subtle honeycomb identity (turquoise/emerald + restrained gold for XB2,
//!   muted crimson + restrained silver for XB3, cool cyan/teal for XBX). The default is *auto*: the
//!   shell follows the selected game in the library.
//! * [`GameThemeChoice`]: the explicit Appearance override (`Auto`/`XB2`/`XB3`/`XBX`/`Neutral`).
//! * [`MotionChoice`]: `Full` or `Reduced motion`. Animation is only ever driven by an operation
//!   that is already running; nothing ticks while the shell is idle.
//!
//! Appearance values live in [`UiPreferences`], which is **view state only**. Nothing here writes
//! `launcher.json` or any core configuration schema; a launcher restart resets them, exactly like
//! the tone and scale choices.
//!
//! The default tone is **dark**: the shell is a game launcher and a stable dark canvas makes the
//! game accent predictable. `Follow system` and `Light` remain explicit choices. The system tone
//! is read through `iced::system::theme()` and `iced::system::theme_changes()`.
//!
//! Manual scaling multiplies the logical sizes the shell passes to widgets, so it composes with
//! the HiDPI scale factor winit already applies instead of replacing it.

use std::fmt;

use iced::gradient;
use iced::theme::Palette;
use iced::widget::{
    button, checkbox, container, pick_list, progress_bar, radio, scrollable, slider, text_input,
};
use iced::{Background, Border, Color, Radians, Shadow, Theme, Vector};
use launcher_core::game::GameKind;

/// What the player selected in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThemeChoice {
    System,
    Light,
    #[default]
    Dark,
}

impl fmt::Display for ThemeChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark];

    pub const fn label(self) -> &'static str {
        match self {
            ThemeChoice::System => "Follow system",
            ThemeChoice::Light => "Light",
            ThemeChoice::Dark => "Dark",
        }
    }

    /// Resolve a choice against the current system tone. `Mode::None` is treated as light.
    pub const fn resolve(self, system_dark: bool) -> ResolvedTheme {
        match self {
            ThemeChoice::System if system_dark => ResolvedTheme::Dark,
            ThemeChoice::System => ResolvedTheme::Light,
            ThemeChoice::Light => ResolvedTheme::Light,
            ThemeChoice::Dark => ResolvedTheme::Dark,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedTheme {
    Light,
    Dark,
}

/// A game skin identity. The shell follows the selected library game unless Appearance overrides
/// it; the neutral skin exists for users who prefer no game branding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameTheme {
    Xb2,
    Xb3,
    Xcx,
    Neutral,
}

impl GameTheme {
    pub const ALL: [GameTheme; 4] = [
        GameTheme::Xb2,
        GameTheme::Xb3,
        GameTheme::Xcx,
        GameTheme::Neutral,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            GameTheme::Xb2 => "xb2",
            GameTheme::Xb3 => "xb3",
            GameTheme::Xcx => "xcx",
            GameTheme::Neutral => "neutral",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            GameTheme::Xb2 => "XB2",
            GameTheme::Xb3 => "XB3",
            GameTheme::Xcx => "XBX",
            GameTheme::Neutral => "Neutral",
        }
    }

    /// The automatic mapping used when the Appearance choice is `Auto`.
    pub const fn for_game(game: GameKind) -> Self {
        match game {
            GameKind::Xc2 => GameTheme::Xb2,
            GameKind::Xc3 => GameTheme::Xb3,
            GameKind::Xcx => GameTheme::Xcx,
            // XB1 uses the neutral slate shell: no brand palette for it is part of this build.
            GameKind::Xc1 => GameTheme::Neutral,
        }
    }

    pub const fn palette(self) -> &'static GamePalette {
        match self {
            GameTheme::Xb2 => &XB2_GAME_PALETTE,
            GameTheme::Xb3 => &XB3_GAME_PALETTE,
            GameTheme::Xcx => &XCX_GAME_PALETTE,
            GameTheme::Neutral => &NEUTRAL_GAME_PALETTE,
        }
    }

    /// Full semantic palette for this skin and tone.
    pub fn palette_for(self, tone: ResolvedTheme) -> ThemePalette {
        let (dark, light) = match self {
            GameTheme::Xb2 => (XB2_DARK, XB2_LIGHT),
            GameTheme::Xb3 => (XB3_DARK, XB3_LIGHT),
            GameTheme::Xcx => (XCX_DARK, XCX_LIGHT),
            GameTheme::Neutral => (NEUTRAL_DARK, NEUTRAL_LIGHT),
        };
        match tone {
            ResolvedTheme::Dark => dark,
            ResolvedTheme::Light => light,
        }
    }
}

impl fmt::Display for GameTheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// The Appearance override: follow the selected game, or pin one skin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GameThemeChoice {
    #[default]
    Auto,
    Xb2,
    Xb3,
    Xcx,
    Neutral,
}

impl GameThemeChoice {
    pub const ALL: [GameThemeChoice; 5] = [
        GameThemeChoice::Auto,
        GameThemeChoice::Xb2,
        GameThemeChoice::Xb3,
        GameThemeChoice::Xcx,
        GameThemeChoice::Neutral,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            GameThemeChoice::Auto => "Auto (follow game)",
            GameThemeChoice::Xb2 => "XB2",
            GameThemeChoice::Xb3 => "XB3",
            GameThemeChoice::Xcx => "XBX",
            GameThemeChoice::Neutral => "Neutral",
        }
    }

    pub const fn resolve(self, selected_game: GameKind) -> GameTheme {
        match self {
            GameThemeChoice::Auto => GameTheme::for_game(selected_game),
            GameThemeChoice::Xb2 => GameTheme::Xb2,
            GameThemeChoice::Xb3 => GameTheme::Xb3,
            GameThemeChoice::Xcx => GameTheme::Xcx,
            GameThemeChoice::Neutral => GameTheme::Neutral,
        }
    }
}

impl fmt::Display for GameThemeChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Whether cheap transitions are allowed. `Reduced` keeps every control in its settled state and
/// stops the operation pulse; it never changes a control's function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MotionChoice {
    #[default]
    Full,
    Reduced,
}

impl MotionChoice {
    pub const ALL: [MotionChoice; 2] = [MotionChoice::Full, MotionChoice::Reduced];

    pub const fn label(self) -> &'static str {
        match self {
            MotionChoice::Full => "Animations on",
            MotionChoice::Reduced => "Reduced motion",
        }
    }

    pub const fn allows_full(self) -> bool {
        matches!(self, MotionChoice::Full)
    }

    /// A gentle 0..1 pulse for a running operation. Reduced motion returns a steady midpoint so
    /// the progress bar keeps its contrast without moving.
    pub fn pulse(self, phase: u8) -> f32 {
        if !self.allows_full() {
            return 0.5;
        }
        let angle = f32::from(phase) * std::f32::consts::FRAC_PI_4;
        0.5 + 0.5 * angle.sin()
    }
}

impl fmt::Display for MotionChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Static honeycomb character for one skin. The view only reads these values: the mesh is
/// evaluated per pixel by the renderer's cached background pipeline, so no line geometry is
/// generated or rebuilt on an idle frame and nothing is ever read from disk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoneycombSkin {
    /// Base cell radius in logical pixels, before the manual interface scale.
    pub radius: f32,
    /// Peak stroke alpha for the accent lines in a dark tone.
    pub accent_alpha: f32,
    /// Peak stroke alpha for the detail lines.
    pub detail_alpha: f32,
    /// One cell in this many uses the detail tone; `0` disables the detail tint entirely.
    pub detail_every: u16,
    /// Strength of the fade toward the window edges (`0.0..=1.0`).
    pub edge_fade: f32,
}

/// XB2: navy/teal canvas with turquoise/emerald lines and occasional warm-gold cells.
/// The alphas stay deliberately low: the shader output is blended in linear space, so a value
/// around `0.05` already reads as a faint line on the deep navy canvas.
pub static XB2_HONEYCOMB: HoneycombSkin = HoneycombSkin {
    radius: 32.0,
    accent_alpha: 0.05,
    detail_alpha: 0.04,
    detail_every: 6,
    edge_fade: 0.9,
};

/// XB3: graphite canvas with muted crimson lines and occasional restrained silver cells.
pub static XB3_HONEYCOMB: HoneycombSkin = HoneycombSkin {
    radius: 34.0,
    accent_alpha: 0.045,
    detail_alpha: 0.035,
    detail_every: 5,
    edge_fade: 0.88,
};

/// XBX: cool cyan/teal canvas with deep teal detail cells and a finer mesh.
pub static XCX_HONEYCOMB: HoneycombSkin = HoneycombSkin {
    radius: 30.0,
    accent_alpha: 0.055,
    detail_alpha: 0.06,
    detail_every: 4,
    edge_fade: 0.9,
};

/// Neutral: a quieter slate mesh with the cool blue accent and no strong metal tint.
pub static NEUTRAL_HONEYCOMB: HoneycombSkin = HoneycombSkin {
    radius: 36.0,
    accent_alpha: 0.04,
    detail_alpha: 0.03,
    detail_every: 7,
    edge_fade: 0.84,
};

/// Accent identity for a game skin. `detail` is the restrained secondary accent (warm gold for
/// XB2, silver for XB3, deep teal for XBX); `accent_soft` is the low-contrast selected wash.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GamePalette {
    pub id: &'static str,
    pub label: &'static str,
    pub accent: Color,
    pub accent_strong: Color,
    pub accent_soft: Color,
    pub detail: Color,
    pub honeycomb: HoneycombSkin,
}

/// XB2: deep navy + dark teal surfaces, emerald/turquoise accent, restrained warm gold.
pub const XB2_GAME_PALETTE: GamePalette = GamePalette {
    id: "xb2",
    label: "XB2",
    accent: Color::from_rgb8(0x2f, 0xd6, 0xb0),
    accent_strong: Color::from_rgb8(0x61, 0xf0, 0xcf),
    accent_soft: Color::from_rgb8(0x10, 0x3b, 0x38),
    detail: Color::from_rgb8(0xd9, 0xb4, 0x5a),
    honeycomb: XB2_HONEYCOMB,
};

/// XB3: graphite + cool dark surfaces, muted crimson accent, restrained silver.
pub const XB3_GAME_PALETTE: GamePalette = GamePalette {
    id: "xb3",
    label: "XB3",
    accent: Color::from_rgb8(0xc8, 0x50, 0x5f),
    accent_strong: Color::from_rgb8(0xe0, 0x6a, 0x78),
    accent_soft: Color::from_rgb8(0x2c, 0x1c, 0x22),
    detail: Color::from_rgb8(0xc8, 0xcd, 0xd6),
    honeycomb: XB3_HONEYCOMB,
};

/// XBX: cool cyan on deep blue-teal surfaces, with a deeper teal secondary for detail cells.
pub const XCX_GAME_PALETTE: GamePalette = GamePalette {
    id: "xcx",
    label: "XBX",
    accent: Color::from_rgb8(0x39, 0xc5, 0xd6),
    accent_strong: Color::from_rgb8(0x6f, 0xe3, 0xf0),
    accent_soft: Color::from_rgb8(0x10, 0x2d, 0x3b),
    detail: Color::from_rgb8(0x20, 0x7b, 0x91),
    honeycomb: XCX_HONEYCOMB,
};

/// Neutral: a calm slate skin with a cool blue accent.
pub const NEUTRAL_GAME_PALETTE: GamePalette = GamePalette {
    id: "neutral",
    label: "Neutral",
    accent: Color::from_rgb8(0x5b, 0x7c, 0xfa),
    accent_strong: Color::from_rgb8(0x7d, 0x97, 0xff),
    accent_soft: Color::from_rgb8(0x23, 0x2b, 0x45),
    detail: Color::from_rgb8(0xb9, 0xc2, 0xd0),
    honeycomb: NEUTRAL_HONEYCOMB,
};

/// Semantic surface/text colours. Views never invent a colour outside this set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThemePalette {
    pub background: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub surface_selected: Color,
    pub border: Color,
    pub text: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub accent_strong: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub focus: Color,
    pub disabled: Color,
}

impl ThemePalette {
    /// Map the semantic tokens onto iced's built-in `Palette`, which drives the default widget
    /// styles (text inputs, pick lists, scrollbars) the shell still uses.
    pub const fn iced(self) -> Palette {
        Palette {
            background: self.background,
            text: self.text,
            primary: self.accent,
            success: self.success,
            warning: self.warning,
            danger: self.danger,
        }
    }
}

const XB2_DARK: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0x0b, 0x12, 0x20),
    surface: Color::from_rgb8(0x0f, 0x1a, 0x2a),
    surface_alt: Color::from_rgb8(0x13, 0x26, 0x3a),
    surface_selected: Color::from_rgb8(0x10, 0x3b, 0x38),
    border: Color::from_rgb8(0x24, 0x40, 0x52),
    text: Color::from_rgb8(0xea, 0xf4, 0xf2),
    text_muted: Color::from_rgb8(0xa9, 0xbe, 0xbc),
    accent: XB2_GAME_PALETTE.accent,
    accent_strong: XB2_GAME_PALETTE.accent_strong,
    success: Color::from_rgb8(0x43, 0xc9, 0x8a),
    warning: Color::from_rgb8(0xd9, 0xb4, 0x5a),
    danger: Color::from_rgb8(0xff, 0x6f, 0x7d),
    focus: Color::from_rgb8(0x7e, 0xf0, 0xd6),
    disabled: Color::from_rgb8(0x6a, 0x7f, 0x8c),
};

const XB2_LIGHT: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0xee, 0xf4, 0xf4),
    surface: Color::from_rgb8(0xff, 0xff, 0xff),
    surface_alt: Color::from_rgb8(0xe2, 0xee, 0xee),
    surface_selected: Color::from_rgb8(0xd2, 0xef, 0xea),
    border: Color::from_rgb8(0xc2, 0xd6, 0xd6),
    text: Color::from_rgb8(0x10, 0x20, 0x24),
    text_muted: Color::from_rgb8(0x33, 0x4a, 0x50),
    accent: Color::from_rgb8(0x0b, 0x6f, 0x5c),
    accent_strong: Color::from_rgb8(0x08, 0x59, 0x49),
    success: Color::from_rgb8(0x23, 0x7a, 0x51),
    warning: Color::from_rgb8(0x8a, 0x62, 0x0f),
    danger: Color::from_rgb8(0xb0, 0x30, 0x3c),
    focus: Color::from_rgb8(0x0b, 0x6f, 0x5c),
    disabled: Color::from_rgb8(0x8a, 0xa0, 0xa6),
};

const XB3_DARK: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0x10, 0x12, 0x15),
    surface: Color::from_rgb8(0x17, 0x1a, 0x1f),
    surface_alt: Color::from_rgb8(0x20, 0x24, 0x2b),
    surface_selected: Color::from_rgb8(0x2c, 0x1c, 0x22),
    border: Color::from_rgb8(0x31, 0x36, 0x40),
    text: Color::from_rgb8(0xec, 0xef, 0xf3),
    text_muted: Color::from_rgb8(0xa5, 0xad, 0xb8),
    accent: XB3_GAME_PALETTE.accent,
    accent_strong: XB3_GAME_PALETTE.accent_strong,
    success: Color::from_rgb8(0x4a, 0xa8, 0x78),
    warning: Color::from_rgb8(0xcf, 0xa1, 0x4e),
    danger: Color::from_rgb8(0xe8, 0x5d, 0x6a),
    focus: Color::from_rgb8(0xe0, 0x85, 0x90),
    disabled: Color::from_rgb8(0x70, 0x79, 0x86),
};

const XB3_LIGHT: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0xf2, 0xf3, 0xf5),
    surface: Color::from_rgb8(0xff, 0xff, 0xff),
    surface_alt: Color::from_rgb8(0xe8, 0xea, 0xee),
    surface_selected: Color::from_rgb8(0xf3, 0xe2, 0xe5),
    border: Color::from_rgb8(0xd2, 0xd6, 0xdd),
    text: Color::from_rgb8(0x1a, 0x1d, 0x22),
    text_muted: Color::from_rgb8(0x42, 0x4a, 0x55),
    accent: Color::from_rgb8(0xa6, 0x2f, 0x3e),
    accent_strong: Color::from_rgb8(0x8c, 0x24, 0x32),
    success: Color::from_rgb8(0x2d, 0x7a, 0x4f),
    warning: Color::from_rgb8(0x8c, 0x66, 0x14),
    danger: Color::from_rgb8(0xa5, 0x2f, 0x3c),
    focus: Color::from_rgb8(0xa6, 0x2f, 0x3e),
    disabled: Color::from_rgb8(0x99, 0xa1, 0xac),
};

const XCX_DARK: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0x10, 0x1c, 0x26),
    surface: Color::from_rgb8(0x14, 0x25, 0x2f),
    surface_alt: Color::from_rgb8(0x1b, 0x35, 0x42),
    surface_selected: Color::from_rgb8(0x10, 0x2d, 0x3b),
    border: Color::from_rgb8(0x24, 0x50, 0x5e),
    text: Color::from_rgb8(0xe8, 0xf6, 0xf8),
    text_muted: Color::from_rgb8(0x9d, 0xbb, 0xc5),
    accent: XCX_GAME_PALETTE.accent,
    accent_strong: XCX_GAME_PALETTE.accent_strong,
    success: Color::from_rgb8(0x3f, 0xc9, 0x8a),
    warning: Color::from_rgb8(0xd9, 0xb4, 0x5a),
    danger: Color::from_rgb8(0xff, 0x6f, 0x7d),
    focus: Color::from_rgb8(0x7a, 0xf0, 0xf5),
    disabled: Color::from_rgb8(0x6a, 0x87, 0x94),
};

const XCX_LIGHT: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0xed, 0xf6, 0xf7),
    surface: Color::from_rgb8(0xff, 0xff, 0xff),
    surface_alt: Color::from_rgb8(0xe0, 0xf0, 0xf2),
    surface_selected: Color::from_rgb8(0xcf, 0xea, 0xee),
    border: Color::from_rgb8(0xbc, 0xd6, 0xdb),
    text: Color::from_rgb8(0x0a, 0x1c, 0x22),
    text_muted: Color::from_rgb8(0x2f, 0x4c, 0x56),
    accent: Color::from_rgb8(0x0e, 0x65, 0x73),
    accent_strong: Color::from_rgb8(0x20, 0x7b, 0x91),
    success: Color::from_rgb8(0x23, 0x7a, 0x51),
    warning: Color::from_rgb8(0x8a, 0x62, 0x0f),
    danger: Color::from_rgb8(0xb0, 0x30, 0x3c),
    focus: Color::from_rgb8(0x0e, 0x65, 0x73),
    disabled: Color::from_rgb8(0x8a, 0xa4, 0xaa),
};

const NEUTRAL_DARK: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0x14, 0x16, 0x1b),
    surface: Color::from_rgb8(0x1b, 0x1e, 0x25),
    surface_alt: Color::from_rgb8(0x23, 0x27, 0x30),
    surface_selected: Color::from_rgb8(0x27, 0x2d, 0x42),
    border: Color::from_rgb8(0x33, 0x39, 0x45),
    text: Color::from_rgb8(0xea, 0xed, 0xf3),
    text_muted: Color::from_rgb8(0xa6, 0xae, 0xbb),
    accent: NEUTRAL_GAME_PALETTE.accent,
    accent_strong: NEUTRAL_GAME_PALETTE.accent_strong,
    success: Color::from_rgb8(0x3f, 0xa9, 0x6b),
    warning: Color::from_rgb8(0xd5, 0xa6, 0x42),
    danger: Color::from_rgb8(0xff, 0x6b, 0x7a),
    focus: Color::from_rgb8(0x8f, 0xa8, 0xff),
    disabled: Color::from_rgb8(0x6c, 0x76, 0x83),
};

const NEUTRAL_LIGHT: ThemePalette = ThemePalette {
    background: Color::from_rgb8(0xf4, 0xf5, 0xf7),
    surface: Color::from_rgb8(0xff, 0xff, 0xff),
    surface_alt: Color::from_rgb8(0xec, 0xee, 0xf2),
    surface_selected: Color::from_rgb8(0xe6, 0xeb, 0xff),
    border: Color::from_rgb8(0xd4, 0xd9, 0xe1),
    text: Color::from_rgb8(0x1b, 0x1d, 0x22),
    text_muted: Color::from_rgb8(0x3e, 0x46, 0x52),
    accent: Color::from_rgb8(0x3a, 0x56, 0xc8),
    accent_strong: Color::from_rgb8(0x2c, 0x44, 0xa8),
    success: Color::from_rgb8(0x2e, 0x7d, 0x4f),
    warning: Color::from_rgb8(0x9a, 0x6b, 0x12),
    danger: Color::from_rgb8(0xb2, 0x3b, 0x3b),
    focus: Color::from_rgb8(0x3a, 0x56, 0xc8),
    disabled: Color::from_rgb8(0x98, 0xa1, 0xad),
};

/// Logical spacing steps, multiplied by the interface scale before use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spacing {
    pub xs: f32,
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
    pub xl: f32,
    pub xxl: f32,
}

impl Spacing {
    pub const fn scaled(self, scale: f32) -> Spacing {
        Spacing {
            xs: self.xs * scale,
            sm: self.sm * scale,
            md: self.md * scale,
            lg: self.lg * scale,
            xl: self.xl * scale,
            xxl: self.xxl * scale,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Radii {
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
    pub pill: f32,
}

impl Radii {
    pub const fn scaled(self, scale: f32) -> Radii {
        Radii {
            sm: self.sm * scale,
            md: self.md * scale,
            lg: self.lg * scale,
            pill: self.pill * scale,
        }
    }
}

/// Logical type sizes. `display` is the Overview title, `title` a card heading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Typography {
    pub display: f32,
    pub title: f32,
    pub body: f32,
    pub label: f32,
    pub small: f32,
}

impl Typography {
    pub const fn scaled(self, scale: f32) -> Typography {
        Typography {
            display: self.display * scale,
            title: self.title * scale,
            body: self.body * scale,
            label: self.label * scale,
            small: self.small * scale,
        }
    }
}

/// One immutable token set. Game skins differ by the `game` field; light/dark differ by surface
/// and text values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThemeTokens {
    pub palette: ThemePalette,
    pub spacing: Spacing,
    pub radii: Radii,
    pub typography: Typography,
    pub game: GamePalette,
    pub tone: ResolvedTheme,
    pub motion: MotionChoice,
}

impl ThemeTokens {
    /// Blend a semantic surface with the accent for hover/selected washes.
    pub fn accent_wash(self, base: Color, strength: f32) -> Color {
        mix(base, self.palette.accent, strength)
    }

    /// A readable text colour on top of the accent fill.
    /// A readable text colour on top of the accent fill. Picks whichever of the dark ink or white
    /// has the higher contrast, so every skin/tone combination stays legible.
    pub fn on_accent(self) -> Color {
        let ink = Color::from_rgb8(0x08, 0x12, 0x10);
        if contrast_ratio(ink, self.palette.accent)
            >= contrast_ratio(Color::WHITE, self.palette.accent)
        {
            ink
        } else {
            Color::WHITE
        }
    }

    pub fn card_shadow(self) -> Shadow {
        if self.tone.is_dark() {
            Shadow {
                color: Color::BLACK.scale_alpha(0.20),
                offset: Vector::new(0.0, 1.0),
                blur_radius: 6.0,
            }
        } else {
            Shadow {
                color: Color::BLACK.scale_alpha(0.06),
                offset: Vector::new(0.0, 1.0),
                blur_radius: 3.0,
            }
        }
    }

    /// The app canvas: a quiet vertical gradient rather than a flat fill. The tint is strongest
    /// at the top edge and fades into a layered, slightly lighter surface at the bottom, so the
    /// shell reads as a stack of surfaces without an image or an overlay.
    pub fn canvas_gradient(self) -> gradient::Linear {
        let tint = if self.tone.is_dark() { 0.055 } else { 0.035 };
        let top = mix(self.palette.background, self.palette.accent, tint);
        let bottom = mix(
            self.palette.background,
            self.palette.surface_alt,
            if self.tone.is_dark() { 0.52 } else { 0.34 },
        );
        gradient::Linear::new(VERTICAL)
            .add_stop(0.0, top)
            .add_stop(0.62, self.palette.background)
            .add_stop(1.0, bottom)
    }

    /// A card surface with a gentle top highlight and a deeper lower half.
    pub fn card_gradient(self) -> gradient::Linear {
        let top = mix(self.palette.surface, self.palette.surface_alt, 0.16);
        let bottom = mix(self.palette.surface, self.palette.surface_alt, 0.52);
        gradient::Linear::new(VERTICAL)
            .add_stop(0.0, top)
            .add_stop(1.0, bottom)
    }

    /// A nested panel/group surface, slightly recessed from its parent card.
    pub fn panel_gradient(self) -> gradient::Linear {
        let top = mix(self.palette.surface_alt, self.palette.surface, 0.22);
        let bottom = self.palette.surface_alt;
        gradient::Linear::new(VERTICAL)
            .add_stop(0.0, top)
            .add_stop(1.0, bottom)
    }
}

impl ResolvedTheme {
    pub const fn is_dark(self) -> bool {
        matches!(self, ResolvedTheme::Dark)
    }

    pub fn name(self, game: GameTheme) -> &'static str {
        match (game, self) {
            (GameTheme::Xb2, ResolvedTheme::Dark) => "XB2 Dark",
            (GameTheme::Xb2, ResolvedTheme::Light) => "XB2 Light",
            (GameTheme::Xb3, ResolvedTheme::Dark) => "XB3 Dark",
            (GameTheme::Xb3, ResolvedTheme::Light) => "XB3 Light",
            (GameTheme::Xcx, ResolvedTheme::Dark) => "XBX Dark",
            (GameTheme::Xcx, ResolvedTheme::Light) => "XBX Light",
            (GameTheme::Neutral, ResolvedTheme::Dark) => "Neutral Dark",
            (GameTheme::Neutral, ResolvedTheme::Light) => "Neutral Light",
        }
    }

    /// The complete token set for this tone and game. Cheap to copy; no allocation and no I/O.
    pub fn tokens(self, game: GameTheme) -> ThemeTokens {
        ThemeTokens {
            palette: game.palette_for(self),
            spacing: Spacing {
                xs: 2.0,
                sm: 4.0,
                md: 8.0,
                lg: 12.0,
                xl: 18.0,
                xxl: 26.0,
            },
            radii: Radii {
                sm: 4.0,
                md: 7.0,
                lg: 10.0,
                pill: 999.0,
            },
            typography: Typography {
                display: 28.0,
                title: 16.0,
                body: 13.0,
                label: 12.0,
                small: 11.0,
            },
            game: *game.palette(),
            tone: self,
            motion: MotionChoice::Full,
        }
    }

    pub fn iced(self, game: GameTheme) -> Theme {
        Theme::custom(self.name(game), self.tokens(game).palette.iced())
    }
}

/// Manual interface preferences. The defaults are the contract: dark, 100%, auto game skin, full
/// animation. These are view state; they do not enter any launcher-core configuration schema.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiPreferences {
    pub theme: ThemeChoice,
    pub game_theme: GameThemeChoice,
    pub motion: MotionChoice,
    pub scale: f32,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::Dark,
            game_theme: GameThemeChoice::Auto,
            motion: MotionChoice::Full,
            scale: 1.0,
        }
    }
}

impl UiPreferences {
    pub const MIN_SCALE: f32 = 0.8;
    pub const MAX_SCALE: f32 = 1.5;
    pub const SCALE_STEP: f32 = 0.05;

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale.clamp(Self::MIN_SCALE, Self::MAX_SCALE);
    }

    pub fn increase_scale(&mut self) {
        self.set_scale(self.scale + Self::SCALE_STEP);
    }

    pub fn decrease_scale(&mut self) {
        self.set_scale(self.scale - Self::SCALE_STEP);
    }

    /// Scale a logical pixel value. The result still flows through winit's HiDPI scale factor.
    pub fn px(&self, value: f32) -> f32 {
        value * self.scale
    }

    /// Resolve the selected tone against the system tone.
    pub const fn resolve(&self, system_dark: bool) -> ResolvedTheme {
        self.theme.resolve(system_dark)
    }

    /// The game skin after applying the manual override (or following the selected game).
    pub const fn resolve_game(&self, selected_game: GameKind) -> GameTheme {
        self.game_theme.resolve(selected_game)
    }

    /// Tokens already multiplied by the manual interface scale.
    pub fn tokens(&self, system_dark: bool, selected_game: GameKind) -> ThemeTokens {
        let tone = self.resolve(system_dark);
        let tokens = tone.tokens(self.resolve_game(selected_game));
        ThemeTokens {
            palette: tokens.palette,
            spacing: tokens.spacing.scaled(self.scale),
            radii: tokens.radii.scaled(self.scale),
            typography: tokens.typography.scaled(self.scale),
            game: tokens.game,
            tone,
            motion: self.motion,
        }
    }

    pub fn percent(&self) -> u32 {
        (self.scale * 100.0).round() as u32
    }
}

// ---------------------------------------------------------------------------------------------
// Colour helpers
// ---------------------------------------------------------------------------------------------

/// A top-to-bottom linear gradient. iced measures its angle from the positive y axis after
/// subtracting a quarter turn, so `PI` runs down the widget bounds and the first stop paints the
/// top edge.
const VERTICAL: Radians = Radians(std::f32::consts::PI);

fn luma(color: Color) -> f32 {
    0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b
}

/// WCAG-style luminance-ratio contrast. Used to pick label colours and asserted in the theme
/// tests. It is not a perceptual colour space, but it is conservative for these palettes.
fn contrast_ratio(a: Color, b: Color) -> f32 {
    let (x, y) = (luma(a), luma(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// Linear blend in sRGB space. `strength` 0 keeps `a`, 1 returns `b`. Public so the view's
/// decorative helpers can darken a metal accent without inventing another colour rule.
pub fn mix_color(a: Color, b: Color, strength: f32) -> Color {
    mix(a, b, strength)
}

/// Linear blend in sRGB space. `strength` 0 keeps `a`, 1 returns `b`.
fn mix(a: Color, b: Color, strength: f32) -> Color {
    let t = strength.clamp(0.0, 1.0);
    Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// Apply an alpha to a colour. Public so the view can tint cached decorative geometry without
/// inventing a second blending rule.
pub fn with_alpha(color: Color, alpha: f32) -> Color {
    Color {
        a: alpha.clamp(0.0, 1.0),
        ..color
    }
}

fn border(color: Color, width: f32, radius: f32) -> Border {
    Border {
        color,
        width,
        radius: radius.into(),
    }
}

/// A top-to-bottom two-stop gradient as a widget background.
fn vertical_background(top: Color, bottom: Color) -> Background {
    gradient::Linear::new(VERTICAL)
        .add_stop(0.0, top)
        .add_stop(1.0, bottom)
        .into()
}

// ---------------------------------------------------------------------------------------------
// Component styles
//
// The shell's views call these instead of iced's built-in style functions. Each closure captures
// one cheap `ThemeTokens` copy; there is no per-frame allocation and no global state.
// ---------------------------------------------------------------------------------------------

/// Which action control variant to render. A single selector lets the view choose a style without
/// branching on three different opaque closure types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

pub fn primary_button(t: ThemeTokens) -> impl Fn(&Theme, button::Status) -> button::Style {
    button_style(t, ButtonKind::Primary)
}

pub fn secondary_button(t: ThemeTokens) -> impl Fn(&Theme, button::Status) -> button::Style {
    button_style(t, ButtonKind::Secondary)
}

pub fn danger_button(t: ThemeTokens) -> impl Fn(&Theme, button::Status) -> button::Style {
    button_style(t, ButtonKind::Danger)
}

/// One concrete style closure for all three button variants. `ButtonKind` is Copy, so keeping the
/// selector inside the closure costs nothing and lets the Actions card pick per action.
pub fn button_style(
    t: ThemeTokens,
    kind: ButtonKind,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| styled_button(t, kind, status)
}

fn styled_button(t: ThemeTokens, kind: ButtonKind, status: button::Status) -> button::Style {
    let palette = t.palette;
    match kind {
        ButtonKind::Primary => {
            let (background, text, border_color) = match status {
                button::Status::Active => (
                    vertical_background(
                        palette.accent,
                        mix(palette.accent, palette.accent_strong, 0.32),
                    ),
                    t.on_accent(),
                    mix(palette.accent_strong, Color::WHITE, 0.18),
                ),
                button::Status::Hovered => (
                    vertical_background(
                        mix(palette.accent, palette.accent_strong, 0.46),
                        mix(palette.accent, palette.accent_strong, 0.14),
                    ),
                    t.on_accent(),
                    palette.accent_strong,
                ),
                button::Status::Pressed => (
                    vertical_background(
                        mix(palette.accent, Color::BLACK, 0.12),
                        mix(palette.accent, Color::BLACK, 0.22),
                    ),
                    t.on_accent(),
                    mix(palette.accent, Color::BLACK, 0.20),
                ),
                button::Status::Disabled => (
                    Background::from(palette.surface_alt),
                    palette.disabled,
                    palette.border,
                ),
            };
            button::Style {
                background: Some(background),
                text_color: text,
                border: border(border_color, 1.0, t.radii.md),
                shadow: if matches!(status, button::Status::Active) && t.tone.is_dark() {
                    // A refined contact highlight, not an outer glow.
                    Shadow {
                        color: with_alpha(palette.accent, 0.12),
                        offset: Vector::new(0.0, 1.0),
                        blur_radius: 3.0,
                    }
                } else {
                    Shadow::default()
                },
                ..button::Style::default()
            }
        }
        ButtonKind::Secondary => {
            let (background, text, border_color) = match status {
                button::Status::Active => (
                    vertical_background(
                        mix(palette.surface_alt, palette.surface, 0.26),
                        palette.surface_alt,
                    ),
                    palette.text,
                    mix(palette.border, palette.accent, 0.12),
                ),
                button::Status::Hovered => (
                    vertical_background(
                        mix(palette.surface_alt, palette.accent, 0.18),
                        mix(palette.surface_alt, palette.accent, 0.08),
                    ),
                    palette.text,
                    palette.accent,
                ),
                button::Status::Pressed => (
                    vertical_background(
                        palette.surface_selected,
                        mix(palette.surface_selected, palette.accent, 0.12),
                    ),
                    palette.text,
                    palette.accent,
                ),
                button::Status::Disabled => (
                    Background::from(palette.surface_alt),
                    palette.disabled,
                    palette.border,
                ),
            };
            button::Style {
                background: Some(background),
                text_color: text,
                border: border(border_color, 1.0, t.radii.md),
                shadow: if matches!(status, button::Status::Active) && t.tone.is_dark() {
                    Shadow {
                        color: Color::BLACK.scale_alpha(0.10),
                        offset: Vector::new(0.0, 1.0),
                        blur_radius: 2.0,
                    }
                } else {
                    Shadow::default()
                },
                ..button::Style::default()
            }
        }
        ButtonKind::Danger => {
            let (background, text, border_color) = match status {
                button::Status::Active => (
                    vertical_background(
                        mix(palette.surface_alt, palette.danger, 0.24),
                        mix(palette.surface_alt, palette.danger, 0.10),
                    ),
                    palette.danger,
                    palette.danger,
                ),
                button::Status::Hovered => (
                    vertical_background(palette.danger, mix(palette.danger, Color::BLACK, 0.12)),
                    Color::WHITE,
                    palette.danger,
                ),
                button::Status::Pressed => (
                    vertical_background(
                        mix(palette.danger, Color::BLACK, 0.16),
                        mix(palette.danger, Color::BLACK, 0.26),
                    ),
                    Color::WHITE,
                    palette.danger,
                ),
                button::Status::Disabled => (
                    Background::from(palette.surface_alt),
                    palette.disabled,
                    palette.border,
                ),
            };
            button::Style {
                background: Some(background),
                text_color: text,
                border: border(border_color, 1.0, t.radii.md),
                shadow: Shadow::default(),
                ..button::Style::default()
            }
        }
    }
}

/// A nav / library row. The selected row gets the skin's selected wash and an accent edge; the
/// unselected row is a quiet ghost button.
pub fn nav_item(
    t: ThemeTokens,
    selected: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        if selected {
            let palette = t.palette;
            let background = match status {
                button::Status::Hovered => vertical_background(
                    mix(palette.surface_selected, palette.accent, 0.18),
                    palette.surface_selected,
                ),
                _ => vertical_background(
                    mix(palette.surface_selected, palette.accent, 0.10),
                    palette.surface_selected,
                ),
            };
            button::Style {
                background: Some(background),
                text_color: palette.text,
                border: border(mix(palette.accent, palette.border, 0.20), 1.0, t.radii.md),
                shadow: if t.tone.is_dark() {
                    // A small inside lift, not a glow around the whole row.
                    Shadow {
                        color: with_alpha(palette.accent, 0.10),
                        offset: Vector::new(0.0, 1.0),
                        blur_radius: 3.0,
                    }
                } else {
                    Shadow::default()
                },
                ..button::Style::default()
            }
        } else {
            let palette = t.palette;
            let (background, text) = match status {
                button::Status::Active => (Color::TRANSPARENT, palette.text_muted),
                button::Status::Hovered => (palette.surface_alt, palette.text),
                button::Status::Pressed => (palette.surface_selected, palette.text),
                button::Status::Disabled => (Color::TRANSPARENT, palette.disabled),
            };
            button::Style {
                background: Some(background.into()),
                text_color: text,
                border: border(Color::TRANSPARENT, 1.0, t.radii.md),
                shadow: Shadow::default(),
                ..button::Style::default()
            }
        }
    }
}

pub fn card_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(t.card_gradient().into()),
        border: border(
            mix(t.palette.border, t.palette.accent, 0.10),
            1.0,
            t.radii.lg,
        ),
        shadow: t.card_shadow(),
        ..container::Style::default()
    }
}

pub fn panel_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(t.panel_gradient().into()),
        border: border(
            mix(t.palette.border, t.palette.accent, 0.08),
            1.0,
            t.radii.md,
        ),
        ..container::Style::default()
    }
}

pub fn subcard_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(t.panel_gradient().into()),
        border: border(
            mix(t.palette.border, t.palette.accent, 0.08),
            1.0,
            t.radii.md,
        ),
        ..container::Style::default()
    }
}

pub fn screen_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(t.canvas_gradient().into()),
        ..container::Style::default()
    }
}

pub fn sidebar_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(vertical_background(
            t.palette.surface,
            mix(t.palette.surface, t.palette.background, 0.28),
        )),
        border: border(t.palette.border, 1.0, 0.0),
        ..container::Style::default()
    }
}

pub fn header_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(vertical_background(
            t.palette.surface,
            mix(t.palette.surface, t.palette.background, 0.20),
        )),
        border: border(t.palette.border, 1.0, 0.0),
        ..container::Style::default()
    }
}

/// A tinted status block: errors use `danger`, warnings `warning`, info `accent`.
pub fn callout_style(t: ThemeTokens, level: StatusTone) -> impl Fn(&Theme) -> container::Style {
    move |_theme| {
        let color = match level {
            StatusTone::Info => t.palette.accent,
            StatusTone::Warning => t.palette.warning,
            StatusTone::Danger => t.palette.danger,
        };
        container::Style {
            background: Some(mix(t.palette.surface_alt, color, 0.12).into()),
            border: border(color, 1.0, t.radii.md),
            ..container::Style::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Info,
    Warning,
    Danger,
}

/// A pill used for PASS/NEEDS badges and compact status labels.
pub fn pill_style(t: ThemeTokens, color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(mix(t.palette.surface_alt, color, 0.16).into()),
        border: border(color, 1.0, t.radii.pill),
        ..container::Style::default()
    }
}

pub fn artwork_style(t: ThemeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(vertical_background(
            mix(t.palette.surface_alt, t.palette.accent, 0.16),
            mix(t.palette.surface_alt, t.palette.accent, 0.05),
        )),
        border: border(
            mix(t.palette.border, t.palette.accent, 0.22),
            1.0,
            t.radii.lg,
        ),
        ..container::Style::default()
    }
}

pub fn input_style(t: ThemeTokens) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    move |_theme, status| {
        let palette = t.palette;
        let (background, border_color) = match status {
            text_input::Status::Active => (palette.surface_alt, palette.border),
            text_input::Status::Hovered => (
                mix(palette.surface_alt, palette.accent, 0.08),
                palette.border,
            ),
            text_input::Status::Focused { .. } => (palette.surface_alt, palette.accent),
            text_input::Status::Disabled => (palette.surface, palette.border),
        };
        text_input::Style {
            background: background.into(),
            border: border(border_color, 1.0, t.radii.md),
            icon: palette.text_muted,
            placeholder: palette.disabled,
            value: if matches!(status, text_input::Status::Disabled) {
                palette.disabled
            } else {
                palette.text
            },
            selection: with_alpha(palette.accent, 0.35),
        }
    }
}

pub fn pick_list_style(t: ThemeTokens) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
    move |_theme, status| {
        let palette = t.palette;
        let (background, border_color) = match status {
            pick_list::Status::Active => (palette.surface_alt, palette.border),
            pick_list::Status::Hovered => (
                mix(palette.surface_alt, palette.accent, 0.08),
                palette.accent,
            ),
            pick_list::Status::Opened { .. } => (palette.surface_selected, palette.accent),
        };
        pick_list::Style {
            text_color: palette.text,
            placeholder_color: palette.disabled,
            handle_color: palette.text_muted,
            background: background.into(),
            border: border(border_color, 1.0, t.radii.md),
        }
    }
}

pub fn progress_style(t: ThemeTokens, pulse: f32) -> impl Fn(&Theme) -> progress_bar::Style {
    move |_theme| {
        let palette = t.palette;
        let bar = if t.motion.allows_full() {
            mix(
                palette.accent,
                palette.accent_strong,
                pulse.clamp(0.0, 1.0) * 0.7,
            )
        } else {
            palette.accent
        };
        progress_bar::Style {
            background: palette.surface_alt.into(),
            bar: bar.into(),
            border: border(palette.border, 1.0, t.radii.pill),
        }
    }
}

pub fn checkbox_style(t: ThemeTokens) -> impl Fn(&Theme, checkbox::Status) -> checkbox::Style {
    move |_theme, status| {
        let (is_checked, hovered, disabled) = match status {
            checkbox::Status::Active { is_checked } => (is_checked, false, false),
            checkbox::Status::Hovered { is_checked } => (is_checked, true, false),
            checkbox::Status::Disabled { is_checked } => (is_checked, false, true),
        };
        let palette = t.palette;
        let checked = is_checked && !disabled;
        let background = if checked {
            if hovered {
                palette.accent_strong
            } else {
                palette.accent
            }
        } else if hovered {
            mix(palette.surface_alt, palette.accent, 0.14)
        } else {
            palette.surface_alt
        };
        checkbox::Style {
            background: background.into(),
            icon_color: if checked {
                t.on_accent()
            } else {
                Color::TRANSPARENT
            },
            border: border(
                if checked {
                    palette.accent_strong
                } else {
                    palette.border
                },
                1.0,
                t.radii.sm,
            ),
            text_color: Some(if disabled {
                palette.disabled
            } else {
                palette.text
            }),
        }
    }
}

pub fn slider_style(t: ThemeTokens) -> impl Fn(&Theme, slider::Status) -> slider::Style {
    move |_theme, status| {
        let palette = t.palette;
        let active = match status {
            slider::Status::Active => palette.accent,
            slider::Status::Hovered | slider::Status::Dragged => palette.accent_strong,
        };
        slider::Style {
            rail: slider::Rail {
                backgrounds: (active.into(), palette.surface_alt.into()),
                width: 4.0,
                border: border(palette.border, 0.0, 2.0),
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle { radius: 7.0 },
                background: active.into(),
                border_width: 1.0,
                border_color: palette.border,
            },
        }
    }
}

pub fn radio_style(t: ThemeTokens) -> impl Fn(&Theme, radio::Status) -> radio::Style {
    move |_theme, status| {
        let (is_selected, hovered) = match status {
            radio::Status::Active { is_selected } => (is_selected, false),
            radio::Status::Hovered { is_selected } => (is_selected, true),
        };
        let palette = t.palette;
        let color = if is_selected || hovered {
            palette.accent
        } else {
            palette.text_muted
        };
        radio::Style {
            background: Color::TRANSPARENT.into(),
            dot_color: if is_selected {
                color
            } else {
                Color::TRANSPARENT
            },
            border_width: 1.0,
            border_color: color,
            text_color: Some(palette.text),
        }
    }
}

pub fn scrollable_style(
    t: ThemeTokens,
) -> impl Fn(&Theme, scrollable::Status) -> scrollable::Style {
    move |_theme, status| {
        let palette = t.palette;
        // Only the scroller itself lifts toward the accent; hovering the content does not.
        let hovered = match status {
            scrollable::Status::Hovered {
                is_horizontal_scrollbar_hovered,
                is_vertical_scrollbar_hovered,
                ..
            } => is_horizontal_scrollbar_hovered || is_vertical_scrollbar_hovered,
            scrollable::Status::Dragged {
                is_horizontal_scrollbar_dragged,
                is_vertical_scrollbar_dragged,
                ..
            } => is_horizontal_scrollbar_dragged || is_vertical_scrollbar_dragged,
            scrollable::Status::Active { .. } => false,
        };
        let scroller = if hovered {
            // Hover lifts the grip toward the skin accent without turning the whole gutter into
            // a solid accent bar.
            mix(palette.text_muted, palette.accent, 0.5)
        } else {
            // A quiet grip in both tones; the pure accent is reserved for hover.
            mix(palette.border, palette.text_muted, 0.22)
        };
        let rail = scrollable::Rail {
            background: Some(palette.surface.into()),
            border: border(Color::TRANSPARENT, 0.0, 2.0),
            scroller: scrollable::Scroller {
                background: with_alpha(scroller, if hovered { 0.9 } else { 0.65 }).into(),
                border: border(Color::TRANSPARENT, 0.0, 2.0),
            },
        };
        scrollable::Style {
            container: container::Style::default(),
            vertical_rail: rail,
            horizontal_rail: rail,
            gap: Some(palette.surface.into()),
            auto_scroll: scrollable::AutoScroll {
                background: palette.surface_alt.into(),
                border: border(palette.border, 1.0, t.radii.pill),
                shadow: t.card_shadow(),
                icon: palette.text_muted,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Color, b: Color) -> f32 {
        contrast_ratio(a, b)
    }

    #[test]
    fn default_is_dark_and_follow_system_is_still_available() {
        let prefs = UiPreferences::default();
        assert_eq!(prefs.theme, ThemeChoice::Dark);
        assert_eq!(prefs.game_theme, GameThemeChoice::Auto);
        assert_eq!(prefs.motion, MotionChoice::Full);
        assert_eq!(prefs.resolve(true), ResolvedTheme::Dark);
        assert_eq!(prefs.resolve(false), ResolvedTheme::Dark);
        assert_eq!(ThemeChoice::System.resolve(true), ResolvedTheme::Dark);
        assert_eq!(ThemeChoice::System.resolve(false), ResolvedTheme::Light);
    }

    #[test]
    fn explicit_theme_wins_over_system_tone() {
        let mut prefs = UiPreferences {
            theme: ThemeChoice::Light,
            ..UiPreferences::default()
        };
        assert_eq!(prefs.resolve(true), ResolvedTheme::Light);
        prefs.theme = ThemeChoice::Dark;
        assert_eq!(prefs.resolve(false), ResolvedTheme::Dark);
    }

    #[test]
    fn manual_scale_is_clamped_and_steps() {
        let mut prefs = UiPreferences::default();
        prefs.set_scale(10.0);
        assert_eq!(prefs.scale, UiPreferences::MAX_SCALE);
        prefs.set_scale(0.0);
        assert_eq!(prefs.scale, UiPreferences::MIN_SCALE);
        prefs.set_scale(1.0);
        prefs.increase_scale();
        assert!((prefs.scale - 1.05).abs() < f32::EPSILON);
        prefs.decrease_scale();
        assert!((prefs.scale - 1.0).abs() < f32::EPSILON);
        assert_eq!(prefs.percent(), 100);
    }

    #[test]
    fn auto_game_theme_follows_the_selected_library_game() {
        let auto = UiPreferences::default();
        assert_eq!(auto.resolve_game(GameKind::Xc2), GameTheme::Xb2);
        assert_eq!(auto.resolve_game(GameKind::Xc3), GameTheme::Xb3);
        assert_eq!(auto.resolve_game(GameKind::Xc1), GameTheme::Neutral);
        assert_eq!(auto.resolve_game(GameKind::Xcx), GameTheme::Xcx);

        let pinned = UiPreferences {
            game_theme: GameThemeChoice::Xb3,
            ..UiPreferences::default()
        };
        assert_eq!(pinned.resolve_game(GameKind::Xc2), GameTheme::Xb3);
        assert_eq!(pinned.resolve_game(GameKind::Xc3), GameTheme::Xb3);
        assert_eq!(pinned.resolve_game(GameKind::Xcx), GameTheme::Xb3);

        let neutral = UiPreferences {
            game_theme: GameThemeChoice::Neutral,
            ..UiPreferences::default()
        };
        assert_eq!(neutral.resolve_game(GameKind::Xc2), GameTheme::Neutral);
        assert_eq!(neutral.resolve_game(GameKind::Xcx), GameTheme::Neutral);

        let xcx = UiPreferences {
            game_theme: GameThemeChoice::Xcx,
            ..UiPreferences::default()
        };
        assert_eq!(xcx.resolve_game(GameKind::Xc2), GameTheme::Xcx);
        assert_eq!(xcx.resolve_game(GameKind::Xc1), GameTheme::Xcx);
    }

    #[test]
    fn every_library_game_selects_a_distinct_skin_and_palette() {
        let auto = UiPreferences::default();
        let mut themes = Vec::new();
        let mut accents = Vec::new();
        for game in GameKind::ALL {
            let theme = auto.resolve_game(game);
            assert!(
                !themes.contains(&theme),
                "{game:?} reused {theme:?} from another library game"
            );
            themes.push(theme);

            let tokens = auto.tokens(true, game);
            assert_eq!(tokens.game.id, theme.id());
            assert_eq!(tokens.game.label, theme.label());
            assert_eq!(tokens.palette.accent, tokens.game.accent);
            assert!(
                !accents.contains(&tokens.game.accent),
                "{game:?} reused another game's accent"
            );
            accents.push(tokens.game.accent);
        }
        assert_eq!(themes.len(), 4);
        assert_eq!(
            themes,
            [
                GameTheme::Xb2,
                GameTheme::Xb3,
                GameTheme::Neutral,
                GameTheme::Xcx
            ]
        );
    }

    #[test]
    fn game_theme_choices_resolve_every_explicit_skin() {
        for game in GameKind::ALL {
            assert_eq!(
                GameThemeChoice::Xb2.resolve(game),
                GameTheme::Xb2,
                "pinned XB2"
            );
            assert_eq!(
                GameThemeChoice::Xb3.resolve(game),
                GameTheme::Xb3,
                "pinned XB3"
            );
            assert_eq!(
                GameThemeChoice::Xcx.resolve(game),
                GameTheme::Xcx,
                "pinned XBX"
            );
            assert_eq!(
                GameThemeChoice::Neutral.resolve(game),
                GameTheme::Neutral,
                "pinned Neutral"
            );
            assert_eq!(
                GameThemeChoice::Auto.resolve(game),
                GameTheme::for_game(game),
                "auto follows the library game"
            );
        }
        assert_eq!(GameThemeChoice::ALL.len(), 5);
    }

    #[test]
    fn palettes_are_distinct_named_and_use_the_skin_accent() {
        let dark = ResolvedTheme::Dark.iced(GameTheme::Xb2);
        let light = ResolvedTheme::Light.iced(GameTheme::Xb2);
        assert_ne!(dark.palette().background, light.palette().background);
        assert!(dark.palette().text != light.palette().text);
        assert!(ResolvedTheme::Dark.is_dark());
        assert!(!ResolvedTheme::Light.is_dark());
        assert_eq!(dark.palette().primary, XB2_GAME_PALETTE.accent);
        assert_eq!(XB2_GAME_PALETTE.id, "xb2");

        let xb3 = ResolvedTheme::Dark.tokens(GameTheme::Xb3);
        assert_eq!(xb3.game.id, "xb3");
        assert_ne!(xb3.palette.accent, dark.palette().primary);
        assert_eq!(xb3.game.honeycomb, XB3_HONEYCOMB);
        assert_eq!(
            ResolvedTheme::Dark.tokens(GameTheme::Xb2).game.honeycomb,
            XB2_HONEYCOMB
        );
        assert_eq!(
            ResolvedTheme::Dark
                .tokens(GameTheme::Neutral)
                .game
                .honeycomb,
            NEUTRAL_HONEYCOMB
        );

        let xcx_dark = ResolvedTheme::Dark.tokens(GameTheme::Xcx);
        let xcx_light = ResolvedTheme::Light.tokens(GameTheme::Xcx);
        assert_eq!(xcx_dark.game.id, "xcx");
        assert_eq!(xcx_dark.game.label, "XBX");
        assert_eq!(xcx_dark.game.honeycomb, XCX_HONEYCOMB);
        assert_eq!(xcx_light.game.honeycomb, XCX_HONEYCOMB);
        assert_eq!(xcx_dark.palette.accent, XCX_GAME_PALETTE.accent);
        assert_eq!(
            xcx_dark.palette.surface_selected,
            XCX_GAME_PALETTE.accent_soft
        );
        assert_eq!(
            xcx_dark.palette.background,
            Color::from_rgb8(0x10, 0x1c, 0x26)
        );
        assert_ne!(
            xcx_dark.palette.accent,
            ResolvedTheme::Dark.tokens(GameTheme::Xb2).palette.accent
        );
        assert_ne!(
            xcx_dark.palette.background,
            ResolvedTheme::Dark
                .tokens(GameTheme::Xb2)
                .palette
                .background
        );
        assert_ne!(
            xcx_dark.palette.background,
            ResolvedTheme::Dark
                .tokens(GameTheme::Neutral)
                .palette
                .background
        );
    }

    #[test]
    fn tokens_scale_spacing_and_type_without_touching_colours() {
        let base = UiPreferences {
            scale: 1.0,
            ..UiPreferences::default()
        };
        let scaled = UiPreferences {
            scale: 1.5,
            ..UiPreferences::default()
        };
        let a = base.tokens(true, GameKind::Xc2);
        let b = scaled.tokens(true, GameKind::Xc2);
        assert_eq!(a.palette.accent, b.palette.accent);
        assert!(b.spacing.lg > a.spacing.lg);
        assert!(b.typography.body > a.typography.body);
        assert!(b.radii.md > a.radii.md);
    }

    #[test]
    fn every_game_and_tone_keeps_text_readable() {
        for game in GameTheme::ALL {
            for tone in [ResolvedTheme::Dark, ResolvedTheme::Light] {
                let palette = tone.tokens(game).palette;
                assert!(
                    contrast(palette.text, palette.background) >= 4.5,
                    "{game:?} {tone:?}: body text on background"
                );
                assert!(
                    contrast(palette.text, palette.surface) >= 4.5,
                    "{game:?} {tone:?}: body text on card surface"
                );
                assert!(
                    contrast(palette.text_muted, palette.surface) >= 3.0,
                    "{game:?} {tone:?}: muted text on card surface"
                );
                assert!(
                    contrast(palette.text, palette.surface_selected) >= 3.0,
                    "{game:?} {tone:?}: text on selected row"
                );
                assert!(
                    contrast(palette.accent, palette.background) >= 2.5,
                    "{game:?} {tone:?}: accent is visible on the canvas"
                );
            }
        }
    }

    #[test]
    fn reduced_motion_settles_the_pulse() {
        assert!(MotionChoice::Full.allows_full());
        assert!(!MotionChoice::Reduced.allows_full());
        assert_eq!(MotionChoice::Reduced.pulse(0), 0.5);
        assert_eq!(MotionChoice::Reduced.pulse(7), 0.5);
        let moving = MotionChoice::Full.pulse(2);
        assert!((0.0..=1.0).contains(&moving));
        assert_ne!(MotionChoice::Full.pulse(0), MotionChoice::Full.pulse(2));
    }

    #[test]
    fn primary_button_text_contrasts_with_its_fill() {
        for game in GameTheme::ALL {
            for tone in [ResolvedTheme::Dark, ResolvedTheme::Light] {
                let t = tone.tokens(game);
                assert!(
                    contrast(t.on_accent(), t.palette.accent) >= 3.0,
                    "{game:?} {tone:?}: button label on accent"
                );
            }
        }
    }

    #[test]
    fn honeycomb_skin_is_static_and_skin_specific() {
        // The view only copies these `'static` parameters; the mesh is evaluated on the GPU by
        // the cached background pipeline and is never read from disk.
        let xb2 = GameTheme::Xb2.palette().honeycomb;
        let xb3 = GameTheme::Xb3.palette().honeycomb;
        let xcx = GameTheme::Xcx.palette().honeycomb;
        let neutral = GameTheme::Neutral.palette().honeycomb;
        assert_eq!(xb2, XB2_HONEYCOMB);
        assert_eq!(xb3, XB3_HONEYCOMB);
        assert_eq!(xcx, XCX_HONEYCOMB);
        assert_eq!(neutral, NEUTRAL_HONEYCOMB);
        assert_ne!(xb2, xb3);
        assert_ne!(xcx, xb2);
        assert_ne!(xcx, xb3);
        assert_ne!(xcx, neutral);
        for skin in [xb2, xb3, xcx, neutral] {
            assert!(skin.radius >= 24.0);
            assert!(skin.accent_alpha > 0.0 && skin.accent_alpha <= 0.2);
            assert!(skin.detail_alpha > 0.0 && skin.detail_alpha <= 0.2);
            assert!(skin.edge_fade > 0.0 && skin.edge_fade <= 1.0);
        }
        assert!(xb2.detail_every > 0 && xb3.detail_every > 0 && xcx.detail_every > 0);
    }

    #[test]
    fn canvas_and_card_gradients_differ_per_tone() {
        let dark = ResolvedTheme::Dark.tokens(GameTheme::Xb2);
        let light = ResolvedTheme::Light.tokens(GameTheme::Xb2);
        assert_ne!(dark.palette.background, light.palette.background);
        // Both gradients carry at least two painted stops; the exact interpolation is the
        // renderer's job, so the test only pins that we did not fall back to a flat fill.
        let dark_canvas = dark.canvas_gradient();
        let light_canvas = light.canvas_gradient();
        assert!(dark_canvas.stops.iter().flatten().count() >= 2);
        assert!(light_canvas.stops.iter().flatten().count() >= 2);
        assert_ne!(
            dark_canvas.stops[0].map(|stop| stop.color),
            light_canvas.stops[0].map(|stop| stop.color),
        );
        assert!(dark.card_gradient().stops.iter().flatten().count() >= 2);
    }
}
