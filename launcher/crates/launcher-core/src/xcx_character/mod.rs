// SPDX-License-Identifier: GPL-3.0-or-later
//! Character identity, eligibility and display names for Xenoblade X Definitive
//! Edition.
//!
//! The launcher and the in-game settings surface need the same answer to three questions: which
//! characters may receive an appearance change, what stable id names each one, and how that
//! character is displayed in the active language. This module answers them from the game's own
//! effective data, never from a name table or a character list in the source:
//!
//! * identity is the game's `pc_id`: `1..=22` are the playable party rows of `DEF_PcList`, and
//!   `0` is the player's Avatar, which has no `DEF_PcList` row;
//! * a duplicate or alternate `DEF_PcList` row resolves to the canonical party row. The supported
//!   2.0.0 data has one such row, `DEF_PCNPC_19` (row 50, UI 2854), a variant of the character at
//!   row 11 that shares its text row and resolves to `pc_id` 11. Eligibility uses the canonical
//!   character's row;
//! * the display name comes from `DEF_PcList.Name` (a text row id) and then
//!   `DEF_PcList_ms.name` in the effective text: the enabled UNBURGER `romfs/ub/common_ms.bdat`
//!   first, otherwise the game's `bdat/<language>/common_ms.bdat`. The spelling is the data's.
//!   The code never corrects it and never keeps a name, so a UNBURGER update shows through.
//!
//! # Eligibility
//!
//! Eligibility is technical compatibility only. A named character is eligible when the row is a
//! playable party row, both the `DEF_PcList` row and its `npc_union` row say female, the engine
//! scale and bust parameters are present and non-zero, and the model has an initialisation path.
//! A missing row, a male row or an unresolved alternate row produces no entry. The character's
//! age is not an eligibility input.
//!
//! The Avatar is special: it is [`PcId::AVATAR`] and is labelled with the interface string
//! [`AVATAR_LABEL`], never a character name. Its compatibility is the per-face decision of
//! `MNU_AvatarCharList`: a female face with a native bust-scale range is compatible, while a male
//! face or a face without a native bust-scale range is unsupported. [`avatar_compatibility`]
//! evaluates one supplied face resource id; [`AvatarCompatibility::Deferred`] means no face row
//! matches the supplied id, including when none is supplied. There is no manual gender selector.
//!
//! The launcher and the runtime use the data differently. The launcher cannot read the current
//! save's Avatar face, so it shows the Avatar row whenever the effective data contains any
//! compatible female Avatar face ([`CharacterCatalog::has_compatible_female_avatar_face`] and
//! [`CharacterData::surface_rows`]). The runtime applies the stored value only to the player's
//! compatible female Avatar model, leaves a male or unsupported Avatar unchanged, and exposes the
//! F1 Avatar row after observing the model.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub mod bdat;

pub use bdat::BdatFile;

/// The Avatar's stable id. The player's character has no `DEF_PcList` row.
pub const AVATAR_PC_ID: PcId = PcId::AVATAR;
/// First stable id of the playable party roster.
pub const FIRST_PARTY_PC_ID: u32 = 1;
/// Last stable id of the playable party roster.
pub const LAST_PARTY_PC_ID: u32 = 22;
/// `npc_union.age` value that means unknown. It is a data convention, not an eligibility rule.
pub const UNKNOWN_AGE: u16 = 65535;
/// `DEF_PcList` and `npc_union` sex value for a female character.
pub const FEMALE_SEX: u16 = 2;
/// `MNU_AvatarCharList.SexType` value for a female player face.
pub const FEMALE_AVATAR_SEX_TYPE: u8 = 1;
/// The interface label for the player's own character. It is not a game character name and must
/// not be resolved through the character text table.
pub const AVATAR_LABEL: &str = "Avatar";
/// Directory the UNBURGER provider installs its RomFS override under.
pub const MOD_DIR_NAME: &str = "UNBURGER";

/// Stable internal character identity. `pc_id` 1 to 22 is a playable party row; `0` is the
/// Avatar. The value never changes with the display language, a UNBURGER release or an equipment
/// change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PcId(pub u32);

impl PcId {
    pub const AVATAR: Self = Self(0);

    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub const fn is_avatar(self) -> bool {
        self.0 == 0
    }

    pub fn is_party(self) -> bool {
        (FIRST_PARTY_PC_ID..=LAST_PARTY_PC_ID).contains(&self.0)
    }
}

impl fmt::Display for PcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u32> for PcId {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IneligibleReason {
    /// The `DEF_PcList` row or its `npc_union` row is male.
    Male,
    /// The two sex fields disagree, so the record cannot be trusted.
    InconsistentSex,
    /// The row is not a playable party row.
    NonPlayable,
    /// No canonical `npc_union` row exists for the character.
    MissingNpcRecord,
    /// The scale, bust or another engine appearance parameter is absent.
    InvalidEngineParams,
    /// The character has no model initialisation path.
    MissingModelPath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eligibility {
    Eligible,
    Ineligible(IneligibleReason),
}

impl Eligibility {
    pub const fn is_eligible(self) -> bool {
        matches!(self, Eligibility::Eligible)
    }
}

/// One row of `DEF_PcList`, decoded to the fields this module uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcRow {
    /// The table row id, which is the stable `pc_id` for the party roster.
    pub row_id: u32,
    /// `DEF_PcList.Name`, the text row id. This is an integer key, not the display string.
    pub name_ref: u32,
    pub face_id: u16,
    pub sex: u16,
    pub scale: u8,
    pub bust: [u8; 3],
    pub ui: u16,
}

/// One row of `npc_union`, decoded to the fields this module uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpcRow {
    pub id: u32,
    pub sex: u8,
    pub age: u16,
    pub path_chr: String,
    pub path_mot: String,
    pub ui: u16,
}

/// One player or NPC face row of `MNU_AvatarCharList`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvatarFaceRow {
    /// The table row id; player faces are 0 to 13.
    pub face_index: u32,
    /// The face resource id used by the character record (58 to 71 for the player faces).
    pub resource_id: u16,
    /// 0 male, 1 female.
    pub sex_type: u8,
    pub age_type: u8,
    pub scale_min: u8,
    pub scale_max: u8,
    pub bust_min: [u8; 3],
    pub bust_max: [u8; 3],
}

impl AvatarFaceRow {
    /// True when the face supports the native bust-scale vector. Male faces carry a zero range.
    pub fn has_native_bust_range(&self) -> bool {
        self.bust_max.iter().all(|value| *value > 0) && self.scale_max > 0
    }
}

/// One canonical character, with its eligibility and its alternate row aliases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Character {
    pub pc_id: PcId,
    /// `DEF_PcList.Name`, resolved through [`CharacterNames`].
    pub name_ref: u32,
    pub sex: u16,
    pub face_id: u16,
    pub scale: u8,
    pub bust: [u8; 3],
    pub eligibility: Eligibility,
    /// The `DEF_PcList` row that defines the canonical character.
    pub source_row: u32,
    /// Alternate `DEF_PcList` rows that resolve to this character.
    pub variant_rows: Vec<u32>,
    /// The canonical `npc_union` row id, equal to `pc_id` for the resolved party row.
    pub npc_id: u32,
    pub model_chr: String,
    pub model_mot: String,
}

impl Character {
    pub fn is_eligible(&self) -> bool {
        self.eligibility.is_eligible()
    }
}

/// The decoded character table. Construction groups `DEF_PcList` rows by their text row reference
/// so an alternate row resolves to its canonical party row, then applies the eligibility predicate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterCatalog {
    characters: Vec<Character>,
    index: BTreeMap<PcId, usize>,
    variants: BTreeMap<u32, PcId>,
    unresolved: Vec<u32>,
    avatar_faces: Vec<AvatarFaceRow>,
}

impl CharacterCatalog {
    /// Build from decoded rows.
    pub fn from_rows(
        pc_rows: &[PcRow],
        npc_rows: &[NpcRow],
        avatar_faces: &[AvatarFaceRow],
    ) -> Self {
        let npc_by_id: BTreeMap<u32, &NpcRow> = npc_rows.iter().map(|row| (row.id, row)).collect();
        let mut groups: BTreeMap<u32, Vec<&PcRow>> = BTreeMap::new();
        for row in pc_rows.iter().filter(|row| row.ui != 0) {
            groups.entry(row.name_ref).or_default().push(row);
        }

        let mut characters = Vec::new();
        let mut variants = BTreeMap::new();
        let mut unresolved = Vec::new();
        for (name_ref, mut rows) in groups {
            rows.sort_by_key(|row| row.row_id);
            let Some(canonical) = rows
                .iter()
                .copied()
                .find(|row| (FIRST_PARTY_PC_ID..=LAST_PARTY_PC_ID).contains(&row.row_id))
            else {
                unresolved.extend(rows.iter().map(|row| row.row_id));
                continue;
            };
            let pc_id = PcId(canonical.row_id);
            let npc = npc_by_id.get(&canonical.row_id).copied();
            let eligibility = evaluate(canonical, npc);
            let mut variant_rows = Vec::new();
            for row in rows.iter().copied() {
                if row.row_id != canonical.row_id {
                    variant_rows.push(row.row_id);
                    variants.insert(row.row_id, pc_id);
                }
            }
            let (model_chr, model_mot) = npc
                .map(|row| (row.path_chr.clone(), row.path_mot.clone()))
                .unwrap_or_default();
            characters.push(Character {
                pc_id,
                name_ref,
                sex: canonical.sex,
                face_id: canonical.face_id,
                scale: canonical.scale,
                bust: canonical.bust,
                eligibility,
                source_row: canonical.row_id,
                variant_rows,
                npc_id: canonical.row_id,
                model_chr,
                model_mot,
            });
        }
        characters.sort_by_key(|character| character.pc_id);
        let index = characters
            .iter()
            .enumerate()
            .map(|(position, character)| (character.pc_id, position))
            .collect();
        Self {
            characters,
            index,
            variants,
            unresolved,
            avatar_faces: avatar_faces.to_vec(),
        }
    }

    /// Build from the `common.bdat` tables.
    pub fn from_common(common: &BdatFile) -> Result<Self, DataError> {
        let pc_table = common
            .table("DEF_PcList")
            .ok_or_else(|| DataError::MissingTable("DEF_PcList".into()))?;
        let npc_table = common
            .table("npc_union")
            .ok_or_else(|| DataError::MissingTable("npc_union".into()))?;
        let pc_rows = decode_pc_rows(&pc_table)?;
        let npc_rows = decode_npc_rows(&npc_table)?;
        let avatar_faces = match common.table("MNU_AvatarCharList") {
            Some(table) => decode_avatar_faces(&table)?,
            None => Vec::new(),
        };
        Ok(Self::from_rows(&pc_rows, &npc_rows, &avatar_faces))
    }

    /// Every canonical character, in `pc_id` order, eligible or not.
    pub fn characters(&self) -> &[Character] {
        &self.characters
    }

    /// The data-derived eligible characters.
    pub fn eligible(&self) -> impl Iterator<Item = &Character> {
        self.characters
            .iter()
            .filter(|character| character.is_eligible())
    }

    pub fn character(&self, pc_id: PcId) -> Option<&Character> {
        self.index
            .get(&pc_id)
            .map(|position| &self.characters[*position])
    }

    /// Resolve any `DEF_PcList` row to its canonical `pc_id`. A row that is canonical maps to
    /// itself; an alternate row maps to its canonical character; an unresolved row maps to nothing.
    pub fn canonical_pc_id(&self, row_id: u32) -> Option<PcId> {
        let candidate = PcId(row_id);
        if self.index.contains_key(&candidate) {
            return Some(candidate);
        }
        self.variants.get(&row_id).copied()
    }

    /// Playable rows that could not be attached to a canonical party row. They receive no entry.
    pub fn unresolved_rows(&self) -> &[u32] {
        &self.unresolved
    }

    pub fn avatar_faces(&self) -> &[AvatarFaceRow] {
        &self.avatar_faces
    }

    pub fn avatar_face_by_resource(&self, resource_id: u16) -> Option<&AvatarFaceRow> {
        self.avatar_faces
            .iter()
            .find(|face| face.resource_id == resource_id)
    }

    pub fn avatar_face_by_index(&self, face_index: u32) -> Option<&AvatarFaceRow> {
        self.avatar_faces
            .iter()
            .find(|face| face.face_index == face_index)
    }

    /// True when at least one `MNU_AvatarCharList` row is a female face with a native bust-scale
    /// range. A surface without the current save face uses this to decide whether it can offer
    /// the Avatar row.
    pub fn has_compatible_female_avatar_face(&self) -> bool {
        self.avatar_faces
            .iter()
            .any(|face| face.sex_type == FEMALE_AVATAR_SEX_TYPE && face.has_native_bust_range())
    }
}

fn evaluate(pc: &PcRow, npc: Option<&NpcRow>) -> Eligibility {
    if pc.ui == 0 {
        return Eligibility::Ineligible(IneligibleReason::NonPlayable);
    }
    let Some(npc) = npc else {
        return Eligibility::Ineligible(IneligibleReason::MissingNpcRecord);
    };
    let npc_sex = npc.sex as u16;
    if pc.sex != npc_sex {
        return Eligibility::Ineligible(IneligibleReason::InconsistentSex);
    }
    if npc_sex != FEMALE_SEX {
        return Eligibility::Ineligible(IneligibleReason::Male);
    }
    if pc.scale == 0 || pc.bust.contains(&0) {
        return Eligibility::Ineligible(IneligibleReason::InvalidEngineParams);
    }
    if npc.path_chr.trim().is_empty() || npc.path_mot.trim().is_empty() {
        return Eligibility::Ineligible(IneligibleReason::MissingModelPath);
    }
    Eligibility::Eligible
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarCompatibility {
    /// No face row matches the supplied face resource id, including when no id was supplied, so
    /// there is no face to evaluate.
    Deferred,
    /// A female face with a native bust-scale range.
    Eligible,
    /// A male face, or a face without a native bust-scale range.
    Unsupported,
}

/// The Avatar rule for one face. `resource_id` is the face resource the character record carries
/// (`MNU_AvatarCharList.ResourceID`, 58 to 71 for the player faces). A `None` or an unknown id
/// resolves to no face row and returns [`AvatarCompatibility::Deferred`].
pub fn avatar_compatibility(
    catalog: &CharacterCatalog,
    resource_id: Option<u16>,
) -> AvatarCompatibility {
    let Some(face) = resource_id.and_then(|id| catalog.avatar_face_by_resource(id)) else {
        return AvatarCompatibility::Deferred;
    };
    if face.sex_type != FEMALE_AVATAR_SEX_TYPE || !face.has_native_bust_range() {
        return AvatarCompatibility::Unsupported;
    }
    AvatarCompatibility::Eligible
}

/// Where a decoded file came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataOrigin {
    /// A loose RomFS file the UNBURGER provider installed.
    Unburger { path: PathBuf },
    /// A member of the game's `sts.ard`, read through `sts.arh`.
    GameArchive { romfs: PathBuf, member: String },
}

/// The text slot the names came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextSlot {
    /// The enabled UNBURGER override.
    Unburger,
    /// The game's active `[system] language`, with the RomFS folder it maps to.
    Game { slot: String, folder: &'static str },
}

/// The effective files behind one decoded character set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataSource {
    pub common: DataOrigin,
    pub common_ms: DataOrigin,
    pub text: TextSlot,
}

/// The effective `DEF_PcList_ms` name table, keyed by the text row id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterNames {
    by_ref: BTreeMap<u32, String>,
    source: DataSource,
}

impl CharacterNames {
    pub fn from_bdat(ms: &BdatFile, source: DataSource) -> Result<Self, DataError> {
        let table = ms
            .table("DEF_PcList_ms")
            .ok_or_else(|| DataError::MissingTable("DEF_PcList_ms".into()))?;
        if !table.has_column("name") {
            return Err(DataError::BadTable(
                "DEF_PcList_ms has no name column".into(),
            ));
        }
        let mut by_ref = BTreeMap::new();
        for row in 0..table.row_count() {
            let Some(row_id) = table.row_id(row) else {
                continue;
            };
            if let Some(name) = table.string(row, "name").filter(|name| !name.is_empty()) {
                by_ref.insert(row_id, name.to_string());
            }
        }
        Ok(Self { by_ref, source })
    }

    pub fn resolve(&self, name_ref: u32) -> Option<&str> {
        self.by_ref.get(&name_ref).map(String::as_str)
    }

    pub fn name_of(&self, character: &Character) -> Option<&str> {
        self.resolve(character.name_ref)
    }

    pub fn source(&self) -> &DataSource {
        &self.source
    }
}

/// A decoded character set: identity, eligibility and the effective names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterData {
    pub catalog: CharacterCatalog,
    pub names: CharacterNames,
    pub source: DataSource,
}

impl CharacterData {
    /// The named data-eligible party characters. A missing name hides the row, so nothing is
    /// shown on a guess.
    pub fn selectable(&self) -> impl Iterator<Item = (&Character, &str)> {
        self.catalog
            .eligible()
            .filter_map(|character| self.names.name_of(character).map(|name| (character, name)))
    }

    /// The rows a surface may show without a save face: the player's Avatar first when the
    /// catalog has a compatible female Avatar face, followed by the named data-eligible party
    /// rows from [`Self::selectable`]. The Avatar is labelled [`AVATAR_LABEL`] because the game
    /// data has no name for it.
    pub fn surface_rows(&self) -> impl Iterator<Item = (PcId, &str)> {
        let avatar = self
            .catalog
            .has_compatible_female_avatar_face()
            .then_some((PcId::AVATAR, AVATAR_LABEL));
        avatar.into_iter().chain(
            self.selectable()
                .map(|(character, name)| (character.pc_id, name)),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataError {
    MissingTable(String),
    BadTable(String),
    Unreadable(String),
    LanguageUnresolved(String),
}

impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataError::MissingTable(name) => {
                write!(f, "the effective data has no {name} table")
            }
            DataError::BadTable(message) => {
                write!(f, "the effective data table is invalid: {message}")
            }
            DataError::Unreadable(message) => {
                write!(f, "the effective data could not be read: {message}")
            }
            DataError::LanguageUnresolved(message) => {
                write!(f, "the active text language is unresolved: {message}")
            }
        }
    }
}

impl std::error::Error for DataError {}

/// Map a `[system] language` slot to the RomFS folder of its text table. `auto` and an unknown
/// name are unresolved; the caller must not guess a language.
pub fn language_folder(slot: &str) -> Option<&'static str> {
    let slot = slot.trim().to_ascii_lowercase();
    match slot.as_str() {
        "japanese" | "ja" | "jp" => Some("jp"),
        "americanenglish" | "britishenglish" | "english" | "en" | "en-us" | "en-gb" => Some("us"),
        "french" | "canadianfrench" | "fr" | "fr-ca" => Some("fr"),
        "german" | "de" | "ge" => Some("ge"),
        "italian" | "it" => Some("it"),
        "spanish" | "latinamericanspanish" | "es" | "es-419" => Some("sp"),
        "korean" | "ko" | "kr" => Some("kr"),
        "simplifiedchinese" | "chinese" | "zh-hans" | "zh-cn" | "cn" => Some("cn"),
        "traditionalchinese" | "taiwanese" | "zh-hant" | "zh-tw" | "tw" => Some("tw"),
        _ => None,
    }
}

fn require_columns(table: &bdat::BdatTable<'_>, names: &[&str]) -> Result<(), DataError> {
    for name in names {
        if !table.has_column(name) {
            return Err(DataError::BadTable(format!(
                "a required column is missing: {name}"
            )));
        }
    }
    Ok(())
}

fn decode_pc_rows(table: &bdat::BdatTable<'_>) -> Result<Vec<PcRow>, DataError> {
    require_columns(
        table,
        &[
            "Name",
            "FaceID",
            "Sex",
            "Scale",
            "BustScaleX",
            "BustScaleY",
            "BustScaleZ",
            "UI",
        ],
    )?;
    let mut rows = Vec::with_capacity(table.row_count());
    for row in 0..table.row_count() {
        let row_id = table
            .row_id(row)
            .ok_or_else(|| DataError::BadTable("DEF_PcList row id".into()))?;
        rows.push(PcRow {
            row_id,
            name_ref: table
                .u16(row, "Name")
                .ok_or_else(|| DataError::BadTable("DEF_PcList.Name".into()))?
                as u32,
            face_id: table
                .u16(row, "FaceID")
                .ok_or_else(|| DataError::BadTable("DEF_PcList.FaceID".into()))?,
            sex: table
                .u16(row, "Sex")
                .ok_or_else(|| DataError::BadTable("DEF_PcList.Sex".into()))?,
            scale: table
                .u8(row, "Scale")
                .ok_or_else(|| DataError::BadTable("DEF_PcList.Scale".into()))?,
            bust: [
                table
                    .u8(row, "BustScaleX")
                    .ok_or_else(|| DataError::BadTable("DEF_PcList.BustScaleX".into()))?,
                table
                    .u8(row, "BustScaleY")
                    .ok_or_else(|| DataError::BadTable("DEF_PcList.BustScaleY".into()))?,
                table
                    .u8(row, "BustScaleZ")
                    .ok_or_else(|| DataError::BadTable("DEF_PcList.BustScaleZ".into()))?,
            ],
            ui: table
                .u16(row, "UI")
                .ok_or_else(|| DataError::BadTable("DEF_PcList.UI".into()))?,
        });
    }
    Ok(rows)
}

fn decode_npc_rows(table: &bdat::BdatTable<'_>) -> Result<Vec<NpcRow>, DataError> {
    require_columns(table, &["sex", "age", "PathChr", "PathMot", "UI"])?;
    let mut rows = Vec::with_capacity(table.row_count());
    for row in 0..table.row_count() {
        let id = table
            .row_id(row)
            .ok_or_else(|| DataError::BadTable("npc_union row id".into()))?;
        rows.push(NpcRow {
            id,
            sex: table
                .u8(row, "sex")
                .ok_or_else(|| DataError::BadTable("npc_union.sex".into()))?,
            age: table
                .u16(row, "age")
                .ok_or_else(|| DataError::BadTable("npc_union.age".into()))?,
            path_chr: table.string(row, "PathChr").unwrap_or_default().to_string(),
            path_mot: table.string(row, "PathMot").unwrap_or_default().to_string(),
            ui: table
                .u16(row, "UI")
                .ok_or_else(|| DataError::BadTable("npc_union.UI".into()))?,
        });
    }
    Ok(rows)
}

fn decode_avatar_faces(table: &bdat::BdatTable<'_>) -> Result<Vec<AvatarFaceRow>, DataError> {
    require_columns(
        table,
        &[
            "ResourceID",
            "SexType",
            "AgeType",
            "ScaleMin",
            "ScaleMax",
            "BustScaleXMin",
            "BustScaleYMin",
            "BustScaleZMin",
            "BustScaleXMax",
            "BustScaleYMax",
            "BustScaleZMax",
        ],
    )?;
    let mut rows = Vec::with_capacity(table.row_count());
    for row in 0..table.row_count() {
        let face_index = table
            .row_id(row)
            .ok_or_else(|| DataError::BadTable("MNU_AvatarCharList row id".into()))?;
        let field = |name: &str| {
            table
                .u8(row, name)
                .ok_or_else(|| DataError::BadTable(format!("MNU_AvatarCharList.{name}")))
        };
        rows.push(AvatarFaceRow {
            face_index,
            resource_id: table
                .u16(row, "ResourceID")
                .ok_or_else(|| DataError::BadTable("MNU_AvatarCharList.ResourceID".into()))?,
            sex_type: field("SexType")?,
            age_type: field("AgeType")?,
            scale_min: field("ScaleMin")?,
            scale_max: field("ScaleMax")?,
            bust_min: [
                field("BustScaleXMin")?,
                field("BustScaleYMin")?,
                field("BustScaleZMin")?,
            ],
            bust_max: [
                field("BustScaleXMax")?,
                field("BustScaleYMax")?,
                field("BustScaleZMax")?,
            ],
        });
    }
    Ok(rows)
}

struct ResolvedFile {
    bytes: Vec<u8>,
    origin: DataOrigin,
}

fn resolve_file(
    unburger: Option<&Path>,
    romfs: &Path,
    candidates: &[String],
    missing: impl FnOnce() -> String,
) -> Result<ResolvedFile, DataError> {
    if let Some(path) = unburger {
        match fs::read(path) {
            Ok(bytes) => {
                return Ok(ResolvedFile {
                    bytes,
                    origin: DataOrigin::Unburger {
                        path: path.to_path_buf(),
                    },
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DataError::Unreadable(format!(
                    "cannot read {}: {error}",
                    path.display()
                )))
            }
        }
    }
    for key in candidates {
        match bdat::read_archive_member(romfs, key) {
            Ok(Some(bytes)) => {
                return Ok(ResolvedFile {
                    bytes,
                    origin: DataOrigin::GameArchive {
                        romfs: romfs.to_path_buf(),
                        member: key.clone(),
                    },
                })
            }
            Ok(None) => continue,
            Err(error) => {
                return Err(DataError::Unreadable(format!("{key}: {error}")));
            }
        }
    }
    Err(DataError::Unreadable(missing()))
}

/// Read the effective character data for an XBX install.
///
/// `install_root` is the folder that holds the `romfs` view and `mods/`. `nxrt_ini` supplies the
/// `[mods]` state and the `[system] language` slot. The UNBURGER loose files win only when the mod
/// is enabled and not pending; otherwise each file falls back to the game's `sts.ard` member. A
/// language that cannot be mapped, or a file that cannot be decoded, is reported instead of
/// guessed.
pub fn load_character_data(
    install_root: &Path,
    nxrt_ini: &Path,
) -> Result<CharacterData, DataError> {
    let paths = crate::setup::xcx::XcxPaths::new(install_root);
    let romfs = paths.romfs_source();
    let mods = crate::mods::state::read_mods_state(nxrt_ini);
    let unburger_active = mods.enabled(MOD_DIR_NAME) && !mods.pending(MOD_DIR_NAME);
    let unburger_root = paths.mods.join(MOD_DIR_NAME).join("romfs").join("ub");

    let ini_text = fs::read_to_string(nxrt_ini).unwrap_or_default();
    let ini = crate::config::writer::Ini::parse(&ini_text);
    let slot = ini.get("system", "language").unwrap_or_default();

    let unburger_common = unburger_root.join("common.bdat");
    let common = resolve_file(
        unburger_active.then_some(unburger_common.as_path()),
        &romfs,
        &["bdat/common.bdat".to_string(), "ub/common.bdat".to_string()],
        || "common.bdat is in neither the UNBURGER payload nor sts.ard".to_string(),
    )?;

    let unburger_ms = unburger_root.join("common_ms.bdat");
    let (common_ms, text) = if unburger_active && unburger_ms.is_file() {
        let bytes = fs::read(&unburger_ms).map_err(|error| {
            DataError::Unreadable(format!("cannot read {}: {error}", unburger_ms.display()))
        })?;
        (
            ResolvedFile {
                bytes,
                origin: DataOrigin::Unburger {
                    path: unburger_ms.clone(),
                },
            },
            TextSlot::Unburger,
        )
    } else {
        let folder = language_folder(&slot).ok_or_else(|| {
            DataError::LanguageUnresolved(format!(
                "[system] language {slot:?} does not name a shipped text folder"
            ))
        })?;
        let member = format!("bdat/{folder}/common_ms.bdat");
        let resolved = resolve_file(
            None,
            &romfs,
            &[member, "ub/common_ms.bdat".to_string()],
            || format!("common_ms.bdat for the {folder} text slot is not in sts.ard"),
        )?;
        (
            resolved,
            TextSlot::Game {
                slot: slot.clone(),
                folder,
            },
        )
    };

    let common_bdat = BdatFile::parse(common.bytes)
        .map_err(|error| DataError::BadTable(format!("common.bdat: {error}")))?;
    let ms_bdat = BdatFile::parse(common_ms.bytes)
        .map_err(|error| DataError::BadTable(format!("common_ms.bdat: {error}")))?;
    let source = DataSource {
        common: common.origin,
        common_ms: common_ms.origin,
        text,
    };
    let catalog = CharacterCatalog::from_common(&common_bdat)?;
    let names = CharacterNames::from_bdat(&ms_bdat, source.clone())?;
    Ok(CharacterData {
        catalog,
        names,
        source,
    })
}

#[cfg(test)]
mod tests;
