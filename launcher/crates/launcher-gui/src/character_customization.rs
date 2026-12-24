// SPDX-License-Identifier: GPL-3.0-or-later
//! Character Customization page state for Xenoblade X.
//!
//! The page is a view model. It reads the same effective character data the in-game surface uses
//! (canonical `pc_id`, effective display name, data-derived eligibility) and holds one draft
//! percentage per row. It never reads or writes the game's appearance record, a save or a model.
//! The only file it saves is the `[xcx]` bust store (`body_avatar_bust` and `body_<pc_id>_bust`)
//! through [`launcher_core::character_prefs`]. It cannot read the current save's Avatar face and
//! has no manual gender selector.
//!
//! The Avatar row is shown first (`PcId::AVATAR`, interface label `Avatar`) when the effective data
//! contains a compatible female Avatar face: a female `MNU_AvatarCharList` row with a native
//! bust-scale range. The named data-eligible party rows follow. When no compatible female Avatar
//! face exists, the Avatar row is absent. A party character is shown only when the catalog marks
//! it eligible and the effective text has a name for it.
//!
//! The runtime applies a stored value only to the matching model. A party change applies live
//! after the runtime has seen the model; an Avatar change applies at its next appearance update,
//! and the runtime applies it only when the current Avatar is a compatible female model. A male or
//! unsupported Avatar, and a party model the runtime cannot identify, keep the original
//! appearance.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use launcher_core::character_prefs::{
    clamp_percent, read_bust_prefs, BustPrefs, MAX_PERCENT, MIN_PERCENT, ORIGINAL_PERCENT,
};
use launcher_core::xcx_character::{load_character_data, DataSource, PcId, TextSlot};

/// One editable character row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterRow {
    pub pc_id: PcId,
    /// The effective display name. It is never saved or used as a key.
    pub name: String,
    draft: u8,
    saved: u8,
}

impl CharacterRow {
    pub fn percent(&self) -> u8 {
        self.draft
    }

    /// True when the draft requests the character's original game-defined appearance.
    pub fn is_original(&self) -> bool {
        self.draft == ORIGINAL_PERCENT
    }

    /// True when the row has an unsaved edit.
    pub fn is_dirty(&self) -> bool {
        self.draft != self.saved
    }
}

/// The page's loaded rows, drafts and the last read or write result.
#[derive(Clone, Debug, Default)]
pub struct CharacterCustomizationPage {
    pub rows: Vec<CharacterRow>,
    pub error: Option<String>,
    pub notice: Option<String>,
    /// A short description of the effective name source, never a file path.
    pub source: Option<String>,
    /// False until the page has tried to read the effective data.
    pub loaded: bool,
    /// The preferences as read from disk, including keys for characters this page does not show.
    /// Reset all uses it to return every present bust key to the original.
    stored: BustPrefs,
    /// Present keys outside the shown rows that Reset all returned to the original.
    reset_extras: BTreeSet<PcId>,
}

impl CharacterCustomizationPage {
    pub fn idle() -> Self {
        Self::default()
    }

    /// Build rows from explicit entries. Used by [`Self::load`] and by the synthetic tests.
    pub fn from_entries(
        entries: impl IntoIterator<Item = (PcId, String)>,
        prefs: &BustPrefs,
    ) -> Self {
        let rows = entries
            .into_iter()
            .map(|(pc_id, name)| {
                let percent = prefs.percent(pc_id);
                CharacterRow {
                    pc_id,
                    name,
                    draft: percent,
                    saved: percent,
                }
            })
            .collect();
        Self {
            rows,
            error: None,
            notice: None,
            source: None,
            loaded: true,
            stored: prefs.clone(),
            reset_extras: BTreeSet::new(),
        }
    }

    /// Read the effective character data and the current preferences.
    ///
    /// A failed read leaves no rows: the page never shows a fabricated or partly resolved list.
    /// The error names the reason and is displayed by the page.
    pub fn load(&mut self, install_root: &Path) {
        let nxrt_ini = install_root.join("nxrt.ini");
        let prefs = read_bust_prefs(&nxrt_ini);
        match load_character_data(install_root, &nxrt_ini) {
            Ok(data) => {
                let source = source_label(&data.source);
                let mut page = Self::from_entries(
                    data.surface_rows()
                        .map(|(pc_id, name)| (pc_id, name.to_string())),
                    &prefs,
                );
                page.source = Some(source);
                *self = page;
            }
            Err(error) => {
                *self = Self {
                    error: Some(format!("Character data is unavailable: {error}")),
                    loaded: true,
                    ..Self::default()
                };
            }
        }
    }

    /// Report that the page cannot read an installation yet.
    pub fn unavailable(&mut self, message: impl Into<String>) {
        *self = Self {
            error: Some(message.into()),
            loaded: true,
            ..Self::default()
        };
    }

    pub fn row(&self, pc_id: PcId) -> Option<&CharacterRow> {
        self.rows.iter().find(|row| row.pc_id == pc_id)
    }

    /// Update one draft. The value is clamped to the accepted range, so a slider or a synthetic
    /// caller cannot put an out-of-range value into the draft.
    pub fn set_percent(&mut self, pc_id: PcId, percent: i64) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.pc_id == pc_id) {
            row.draft = clamp_percent(percent);
            self.notice = None;
            self.error = None;
        }
    }

    /// Return one character to its original appearance.
    pub fn reset_character(&mut self, pc_id: PcId) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.pc_id == pc_id) {
            row.draft = ORIGINAL_PERCENT;
            self.notice = None;
            self.error = None;
        }
    }

    /// Return every shown character to its original appearance. A present bust key for a
    /// character outside the shown rows is reset too; a missing key already means the original.
    pub fn reset_all(&mut self) {
        for row in &mut self.rows {
            row.draft = ORIGINAL_PERCENT;
        }
        self.reset_extras = self
            .stored
            .iter()
            .filter(|(pc_id, percent)| {
                *percent != ORIGINAL_PERCENT && !self.rows.iter().any(|row| row.pc_id == *pc_id)
            })
            .map(|(pc_id, _)| pc_id)
            .collect();
        self.notice = None;
        self.error = None;
    }

    /// The unsaved changes, keyed by canonical id.
    pub fn edits(&self) -> BTreeMap<PcId, u8> {
        let mut edits: BTreeMap<PcId, u8> = self
            .reset_extras
            .iter()
            .map(|pc_id| (*pc_id, ORIGINAL_PERCENT))
            .collect();
        for row in &self.rows {
            if row.is_dirty() {
                edits.insert(row.pc_id, row.draft);
            }
        }
        edits
    }

    pub fn is_dirty(&self) -> bool {
        !self.reset_extras.is_empty() || self.rows.iter().any(CharacterRow::is_dirty)
    }

    /// Record that the current drafts are on disk.
    pub fn mark_saved(&mut self) {
        for row in &mut self.rows {
            row.saved = row.draft;
        }
        self.reset_extras.clear();
    }

    /// The accepted slider bounds.
    pub const RANGE: std::ops::RangeInclusive<u8> = MIN_PERCENT..=MAX_PERCENT;

    /// The value that keeps the original appearance.
    pub const ORIGINAL: u8 = ORIGINAL_PERCENT;
}

fn source_label(source: &DataSource) -> String {
    match &source.text {
        TextSlot::Unburger => "UNBURGER text".to_string(),
        TextSlot::Game { slot, folder } => format!("game text ({slot}, {folder})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{update, App};
    use crate::message::Message;
    use crate::nav::Tab;
    use crate::services::GuiServices;
    use launcher_core::game::GameKind;
    use launcher_core::xcx_character::AVATAR_LABEL;
    use std::path::PathBuf;

    fn page() -> CharacterCustomizationPage {
        let prefs = BustPrefs::from_rows([(PcId::new(11), 105)]);
        CharacterCustomizationPage::from_entries(
            [
                (PcId::new(11), "First".to_string()),
                (PcId::new(13), "Second".to_string()),
            ],
            &prefs,
        )
    }

    fn temp(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "xcx-gui-character-{tag}-{}-{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");
        root
    }

    #[test]
    fn rows_use_the_current_preference_and_missing_keys_are_original() {
        let page = page();
        assert_eq!(page.rows.len(), 2);
        let first = page.row(PcId::new(11)).expect("first row");
        assert_eq!(first.name, "First");
        assert_eq!(first.percent(), 105);
        assert!(!first.is_original());
        let second = page.row(PcId::new(13)).expect("second row");
        assert_eq!(second.percent(), ORIGINAL_PERCENT);
        assert!(second.is_original());
        assert!(!page.is_dirty());
    }

    #[test]
    fn the_avatar_row_uses_the_interface_label_and_the_avatar_bust_key() {
        let root = temp("avatar-row");
        let ini = root.join("nxrt.ini");
        std::fs::write(&ini, "[xcx]\nbody_avatar_bust = 120\n").expect("fixture");
        let prefs = read_bust_prefs(&ini);
        let mut page = CharacterCustomizationPage::from_entries(
            [(PcId::AVATAR, AVATAR_LABEL.to_string())],
            &prefs,
        );
        let row = page.row(PcId::AVATAR).expect("Avatar row");
        assert_eq!(row.name, AVATAR_LABEL);
        assert_eq!(row.name, "Avatar");
        assert_eq!(row.percent(), 120);

        page.set_percent(PcId::AVATAR, 0);
        assert_eq!(page.row(PcId::AVATAR).unwrap().percent(), MIN_PERCENT);
        page.set_percent(PcId::AVATAR, 999);
        assert_eq!(page.row(PcId::AVATAR).unwrap().percent(), MAX_PERCENT);
        page.set_percent(PcId::AVATAR, 118);
        assert_eq!(page.edits().get(&PcId::AVATAR), Some(&118));
        assert_eq!(page.rows.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn slider_values_clamp_to_the_accepted_range() {
        let mut page = page();
        page.set_percent(PcId::new(11), 0);
        assert_eq!(page.row(PcId::new(11)).unwrap().percent(), MIN_PERCENT);
        page.set_percent(PcId::new(11), 999);
        assert_eq!(page.row(PcId::new(11)).unwrap().percent(), MAX_PERCENT);
        page.set_percent(PcId::new(11), 100);
        assert_eq!(page.row(PcId::new(11)).unwrap().percent(), ORIGINAL_PERCENT);
        assert!(page.row(PcId::new(11)).unwrap().is_original());
        // An id that is not shown is never added or changed.
        page.set_percent(PcId::new(14), 120);
        assert!(page.row(PcId::new(14)).is_none());
    }

    #[test]
    fn reset_changes_only_the_named_row_and_reset_all_returns_every_row() {
        let mut page = page();
        page.set_percent(PcId::new(11), 120);
        page.set_percent(PcId::new(13), 80);
        page.reset_character(PcId::new(11));
        assert_eq!(page.row(PcId::new(11)).unwrap().percent(), ORIGINAL_PERCENT);
        assert_eq!(page.row(PcId::new(13)).unwrap().percent(), 80);
        page.reset_all();
        assert!(page.rows.iter().all(CharacterRow::is_original));
    }

    #[test]
    fn edits_are_keyed_by_canonical_id_and_clear_after_a_save() {
        let mut page = page();
        page.set_percent(PcId::new(11), 100);
        page.set_percent(PcId::new(13), 90);
        let edits = page.edits();
        assert_eq!(edits.get(&PcId::new(11)), Some(&ORIGINAL_PERCENT));
        assert_eq!(edits.get(&PcId::new(13)), Some(&90));
        assert!(!edits.contains_key(&PcId::new(12)));
        page.mark_saved();
        assert!(page.edits().is_empty());
        assert!(!page.is_dirty());
    }

    #[test]
    fn a_missing_installation_reports_the_reason_without_rows() {
        let root = temp("empty");
        let mut page = CharacterCustomizationPage::idle();
        page.load(&root);
        assert!(page.loaded);
        assert!(page.rows.is_empty());
        assert!(page.error.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn ctrl(key: &str) -> Message {
        Message::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Character(key.into()),
            modified_key: iced::keyboard::Key::Character(key.into()),
            physical_key: iced::keyboard::key::Physical::Unidentified(
                iced::keyboard::key::NativeCode::Unidentified,
            ),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        })
    }

    #[test]
    fn the_shortcut_opens_the_page_only_for_xcx() {
        let root = temp("shortcut");
        let mut services = GuiServices::headless(root.clone());
        services.install_root_explicit = true;
        let mut app = App::new(services);
        let before = app.tab;
        let _ = update(&mut app, ctrl("."));
        assert_eq!(app.tab, before, "XB2 must ignore the XBX shortcut");
        let _ = update(&mut app, Message::PerformAction("character.save"));
        assert!(
            !root.join("nxrt.ini").exists(),
            "the XBX save action must not write for another title"
        );
        let _ = update(&mut app, Message::GameSelected(GameKind::Xcx));
        let _ = update(&mut app, ctrl("."));
        assert_eq!(app.tab, Tab::CharacterCustomization);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reset_all_returns_every_present_bust_key_to_the_original() {
        let prefs = BustPrefs::from_rows([
            (PcId::AVATAR, 120),
            (PcId::new(11), 105),
            (PcId::new(14), 80),
        ]);
        let mut page = CharacterCustomizationPage::from_entries(
            [(PcId::new(11), "First".to_string())],
            &prefs,
        );
        page.reset_all();
        let edits = page.edits();
        assert_eq!(edits.get(&PcId::AVATAR), Some(&ORIGINAL_PERCENT));
        assert_eq!(edits.get(&PcId::new(14)), Some(&ORIGINAL_PERCENT));
        assert_eq!(edits.get(&PcId::new(11)), Some(&ORIGINAL_PERCENT));
        page.mark_saved();
        assert!(page.edits().is_empty());
    }

    #[test]
    fn the_page_is_offered_only_for_xcx() {
        let root = temp("tabs");
        let mut services = GuiServices::headless(root.clone());
        services.install_root_explicit = true;
        let mut app = App::new(services);
        for game in GameKind::ALL {
            let _ = update(&mut app, Message::GameSelected(game));
            assert_eq!(app.selected_game, game);
            assert_eq!(
                app.visible_tabs().contains(&Tab::CharacterCustomization),
                game == GameKind::Xcx,
                "{} Character Customization visibility",
                game.label()
            );
            assert!(
                app.tab_available(Tab::CharacterCustomization) == (game == GameKind::Xcx),
                "{} capability gate",
                game.label()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
