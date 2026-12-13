// SPDX-License-Identifier: GPL-3.0-or-later
//! The fifteen top-level pages. Navigation is pure data so it can be tested without a window.

use std::fmt;

/// A top-level page in the launcher shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tab {
    Overview,
    Play,
    Setup,
    Graphics,
    Audio,
    Controls,
    InGameFeatures,
    CharacterCustomization,
    VoiceSubtitles,
    Mods,
    Compatibility,
    Updates,
    Diagnostics,
    About,
    Settings,
}

impl Tab {
    /// Stable page order. It is also the keyboard-shortcut order.
    pub const ALL: [Tab; 15] = [
        Tab::Overview,
        Tab::Play,
        Tab::Setup,
        Tab::Graphics,
        Tab::Audio,
        Tab::Controls,
        Tab::InGameFeatures,
        Tab::CharacterCustomization,
        Tab::VoiceSubtitles,
        Tab::Mods,
        Tab::Compatibility,
        Tab::Updates,
        Tab::Diagnostics,
        Tab::About,
        Tab::Settings,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Tab::Overview => "overview",
            Tab::Play => "play",
            Tab::Setup => "setup",
            Tab::Graphics => "graphics",
            Tab::Audio => "audio",
            Tab::Controls => "controls",
            Tab::InGameFeatures => "in-game-features",
            Tab::CharacterCustomization => "character-customization",
            Tab::VoiceSubtitles => "voice-subtitles",
            Tab::Mods => "mods",
            Tab::Compatibility => "compatibility",
            Tab::Updates => "updates",
            Tab::Diagnostics => "diagnostics",
            Tab::About => "about",
            Tab::Settings => "settings",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Play => "Play",
            Tab::Setup => "Setup",
            Tab::Graphics => "Graphics",
            Tab::Audio => "Audio",
            Tab::Controls => "Controls",
            Tab::InGameFeatures => "In-Game Features",
            Tab::CharacterCustomization => "Character Customization",
            Tab::VoiceSubtitles => "Voice Subtitles",
            Tab::Mods => "Mods",
            Tab::Compatibility => "Compatibility",
            Tab::Updates => "Updates",
            Tab::Diagnostics => "Diagnostics",
            Tab::About => "About",
            Tab::Settings => "Settings",
        }
    }

    /// One-line description used by the page header and the accessible tooltip.
    pub const fn description(self) -> &'static str {
        match self {
            Tab::Overview => "Installation readiness, version and one Play action.",
            Tab::Play => "Launch the game once Setup is complete.",
            Tab::Setup => "Prepare the installation from a dump, a package or an existing install.",
            Tab::Graphics => "Game graphics options.",
            Tab::Audio => "Game audio options.",
            Tab::Controls => "Controller and keyboard settings.",
            Tab::InGameFeatures => "In-game runtime switches.",
            Tab::CharacterCustomization => "Per-character bust scaling for Xenoblade X.",
            Tab::VoiceSubtitles => "Voice subtitle packs.",
            Tab::Mods => "Translation mod and mod folders.",
            Tab::Compatibility => "Backend, target and build information.",
            Tab::Updates => "Launcher image updates.",
            Tab::Diagnostics => "Logs and support information.",
            Tab::About => "Version, license and architecture references.",
            Tab::Settings => "Launcher settings.",
        }
    }

    /// `Ctrl+1` … `Ctrl+0`, `Ctrl+-`, `Ctrl+=`. The string is also shown in the sidebar.
    pub const fn shortcut(self) -> &'static str {
        match self {
            Tab::Overview => "Ctrl+`",
            Tab::Play => "Ctrl+1",
            Tab::Setup => "Ctrl+2",
            Tab::Graphics => "Ctrl+3",
            Tab::Audio => "Ctrl+4",
            Tab::Controls => "Ctrl+5",
            Tab::InGameFeatures => "Ctrl+6",
            Tab::CharacterCustomization => "Ctrl+.",
            Tab::VoiceSubtitles => "Ctrl+7",
            Tab::Mods => "Ctrl+8",
            Tab::Compatibility => "Ctrl+9",
            Tab::Updates => "Ctrl+0",
            Tab::Diagnostics => "Ctrl+-",
            Tab::About => "Ctrl+=",
            Tab::Settings => "Ctrl+,",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .unwrap_or_default()
    }

    /// The upstream five-section shell this page belongs to. Upstream has one window with
    /// Play / Setup / Mods / Settings / About; the native launcher keeps fifteen focused pages
    /// grouped under those same five sections, so every upstream nav destination is reachable.
    pub const fn upstream_section(self) -> &'static str {
        match self {
            Tab::Overview => "Play",
            Tab::Play => "Play",
            Tab::Setup => "Setup",
            Tab::Graphics
            | Tab::Audio
            | Tab::Controls
            | Tab::InGameFeatures
            | Tab::CharacterCustomization
            | Tab::VoiceSubtitles => "Settings",
            Tab::Mods | Tab::Compatibility | Tab::Updates | Tab::Diagnostics => "Mods",
            Tab::About => "About",
            Tab::Settings => "Settings",
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn previous(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    /// Resolve the physical key character used with Ctrl. `=` and `+` both select About so the
    /// shortcut works with and without Shift on common layouts.
    pub fn from_shortcut(key: &str) -> Option<Self> {
        match key {
            "`" => Some(Tab::Overview),
            "1" => Some(Tab::Play),
            "2" => Some(Tab::Setup),
            "3" => Some(Tab::Graphics),
            "4" => Some(Tab::Audio),
            "5" => Some(Tab::Controls),
            "6" => Some(Tab::InGameFeatures),
            "." => Some(Tab::CharacterCustomization),
            "7" => Some(Tab::VoiceSubtitles),
            "8" => Some(Tab::Mods),
            "9" => Some(Tab::Compatibility),
            "0" => Some(Tab::Updates),
            "-" => Some(Tab::Diagnostics),
            "=" | "+" => Some(Tab::About),
            "," => Some(Tab::Settings),
            _ => None,
        }
    }
}

impl fmt::Display for Tab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_tabs_are_unique_and_in_shortcut_order() {
        assert_eq!(Tab::ALL.len(), 15);
        for (index, tab) in Tab::ALL.iter().enumerate() {
            assert_eq!(tab.index(), index);
            assert_eq!(
                Tab::from_shortcut(tab.shortcut().trim_start_matches("Ctrl+")),
                Some(*tab)
            );
            for other in &Tab::ALL[index + 1..] {
                assert_ne!(tab.id(), other.id());
                assert_ne!(tab.label(), other.label());
            }
        }
    }

    #[test]
    fn next_and_previous_wrap() {
        assert_eq!(Tab::Overview.previous(), Tab::Settings);
        assert_eq!(Tab::Settings.next(), Tab::Overview);
        let mut tab = Tab::Overview;
        for _ in 0..Tab::ALL.len() {
            tab = tab.next();
        }
        assert_eq!(tab, Tab::Overview);
    }

    #[test]
    fn every_page_maps_to_one_of_the_five_upstream_sections() {
        let sections = [
            Tab::Play.upstream_section(),
            Tab::Setup.upstream_section(),
            Tab::Mods.upstream_section(),
            Tab::Settings.upstream_section(),
            Tab::About.upstream_section(),
        ];
        assert_eq!(sections, ["Play", "Setup", "Mods", "Settings", "About"]);
        for tab in Tab::ALL {
            assert!(
                ["Play", "Setup", "Mods", "Settings", "About"].contains(&tab.upstream_section()),
                "{} has no upstream section",
                tab.label()
            );
        }
    }

    #[test]
    fn unknown_shortcut_is_ignored() {
        assert_eq!(Tab::from_shortcut("x"), None);
        assert_eq!(Tab::from_shortcut("F1"), None);
    }
}
