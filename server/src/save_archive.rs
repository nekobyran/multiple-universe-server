//! Strict, per-player full-save archives.
//!
//! A `.wxsave` is a gzip-compressed JSON document. It contains gameplay state
//! only: account credentials, password hashes, device identifiers and the
//! administrator token are deliberately absent. Importing replaces one
//! player's save rows in one SQLite transaction and first writes a verified
//! rollback archive beside the database.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const FORMAT: &str = "astracraft2.full-save";
pub const VERSION: u32 = 1;
pub const MAX_COMPRESSED_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
const MAX_SETTINGS: usize = 8192;
const MAX_CORES: usize = 4096;
const MAX_BLUEPRINTS: usize = 4096;
const MAX_SELECTED: usize = 256;
const MAX_ITEMS: usize = 65536;
const MAX_PARTIES: usize = 1024;
const MAX_TEXTS: usize = 8192;
pub const ROLLBACK_DIRECTORY: &str = "save-rollbacks";

#[derive(Debug)]
pub enum SaveArchiveError {
    Io,
    Corrupt,
    Invalid(&'static str),
    Storage(rusqlite::Error),
    NotFound,
    TargetMismatch,
    Conflict(&'static str),
    RollbackMissing,
    Audit,
    VerifyMismatch,
}

impl SaveArchiveError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io => "archive_io",
            Self::Corrupt => "archive_corrupt",
            Self::Invalid(reason) => reason,
            Self::Storage(_) => "archive_storage",
            Self::NotFound => "player_not_found",
            Self::TargetMismatch => "archive_player_mismatch",
            Self::Conflict(reason) => reason,
            Self::RollbackMissing => "rollback_missing",
            Self::Audit => "archive_audit",
            Self::VerifyMismatch => "archive_verify_mismatch",
        }
    }
}

impl fmt::Display for SaveArchiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.code())
    }
}

impl std::error::Error for SaveArchiveError {}

impl From<rusqlite::Error> for SaveArchiveError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error)
    }
}

impl From<std::io::Error> for SaveArchiveError {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FullSave {
    pub format: String,
    pub version: u32,
    pub created_at: i64,
    pub source: SaveSource,
    pub stats: SaveStats,
    pub game_settings: Vec<GameSetting>,
    pub game_init_cores: Vec<GameInitCore>,
    pub garage_cores: Vec<GarageCore>,
    pub blueprints: Vec<SaveBlueprint>,
    pub selected_blueprints: Vec<SelectedBlueprint>,
    pub active_combat_blueprint: Option<ActiveCombatBlueprint>,
    pub starter_blueprints: Vec<StarterBlueprint>,
    pub guides: Vec<GuideProgress>,
    pub stage_completions: Vec<StageCompletion>,
    pub entitlement: Option<Entitlement>,
    pub owned_items: Vec<OwnedItem>,
    pub equipped_items: Vec<EquippedItem>,
    pub currencies: Vec<CurrencyAccount>,
    pub gift_purchases: Vec<GiftPurchase>,
    pub combat_emoji: Option<CombatEmoji>,
    pub party_maps: Vec<PartyMap>,
    pub party_editors: Vec<PartyEditor>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveSource {
    pub player_id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveStats {
    pub play_seconds: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameSetting {
    pub name: String,
    pub value: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameInitCore {
    pub game_type: String,
    pub block_type: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GarageCore {
    pub garage_type: i64,
    pub block_type: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveBlueprint {
    pub blueprint_id: i64,
    pub garage_mode: i64,
    pub native_data: Vec<u8>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedBlueprint {
    pub garage_mode: i64,
    pub blueprint_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveCombatBlueprint {
    pub blueprint_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StarterBlueprint {
    pub blueprint_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuideProgress {
    pub guide_id: i64,
    pub started: i64,
    pub activated: i64,
    pub completed: i64,
    pub start_text: Option<String>,
    pub completion_text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageCompletion {
    pub stage_id: i64,
    pub category: i64,
    pub stars: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entitlement {
    pub all_catalog: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedItem {
    pub kind: String,
    pub type_id: i64,
    pub amount: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EquippedItem {
    pub slot: i64,
    pub kind: String,
    pub type_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurrencyAccount {
    pub currency: String,
    pub balance: i64,
    pub unlimited: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiftPurchase {
    pub gift_id: i64,
    pub period_key: String,
    pub purchased: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CombatEmoji {
    pub native_literal: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartyMap {
    pub map_id: i64,
    pub name: String,
    pub scene_id: i64,
    pub blocks: Vec<u8>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartyEditor {
    pub party_id: i64,
    pub name: String,
    pub introduction: String,
    pub common_config: String,
    pub game_type_config: String,
    pub editor_match_type: i64,
    pub scene_type: i64,
    pub blocks: Vec<u8>,
    pub items: Vec<u8>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ArchiveSummary {
    pub player_id: i64,
    pub player_name: String,
    pub created_at: i64,
    pub game_settings: usize,
    pub blueprints: usize,
    pub guides: usize,
    pub stages: usize,
    pub owned_items: usize,
    pub party_maps: usize,
    pub party_editors: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RollbackInfo {
    pub file: String,
    pub bytes: u64,
    pub summary: ArchiveSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApplyResult {
    pub player_id: i64,
    pub rollback_file: Option<String>,
    pub summary: ArchiveSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UndoResult {
    pub player_id: i64,
    pub restored_file: String,
    pub summary: ArchiveSummary,
}

impl FullSave {
    pub fn summary(&self) -> ArchiveSummary {
        ArchiveSummary {
            player_id: self.source.player_id,
            player_name: self.source.name.clone(),
            created_at: self.created_at,
            game_settings: self.game_settings.len(),
            blueprints: self.blueprints.len(),
            guides: self.guides.len(),
            stages: self.stage_completions.len(),
            owned_items: self.owned_items.len(),
            party_maps: self.party_maps.len(),
            party_editors: self.party_editors.len(),
        }
    }

    fn validate(&self) -> Result<(), SaveArchiveError> {
        if self.format != FORMAT {
            return Err(SaveArchiveError::Invalid("archive_format"));
        }
        if self.version != VERSION {
            return Err(SaveArchiveError::Invalid("archive_version"));
        }
        if self.created_at < 0 {
            return Err(SaveArchiveError::Invalid("archive_created_at"));
        }
        if self.source.player_id <= 0 {
            return Err(SaveArchiveError::Invalid("archive_player_id"));
        }
        if self.source.name.len() > 256 {
            return Err(SaveArchiveError::Invalid("archive_player_name"));
        }
        if self.stats.play_seconds.is_some_and(|seconds| seconds < 0) {
            return Err(SaveArchiveError::Invalid("archive_play_seconds"));
        }
        if self.game_settings.len() > MAX_SETTINGS
            || self.game_init_cores.len() > MAX_CORES
            || self.garage_cores.len() > MAX_CORES
            || self.blueprints.len() > MAX_BLUEPRINTS
            || self.selected_blueprints.len() > MAX_SELECTED
            || self.starter_blueprints.len() > MAX_BLUEPRINTS
            || self.guides.len() > MAX_TEXTS
            || self.stage_completions.len() > MAX_TEXTS
            || self.owned_items.len() > MAX_ITEMS
            || self.equipped_items.len() > MAX_CORES
            || self.currencies.len() > MAX_CORES
            || self.gift_purchases.len() > MAX_TEXTS
            || self.party_maps.len() > MAX_PARTIES
            || self.party_editors.len() > MAX_PARTIES
        {
            return Err(SaveArchiveError::Invalid("archive_row_limit"));
        }

        let mut text_keys = HashSet::new();
        for row in &self.game_settings {
            bounded_text(&row.name, 256, "archive_setting_name")?;
            if !text_keys.insert(row.name.as_str()) {
                return Err(SaveArchiveError::Invalid("archive_setting_duplicate"));
            }
        }
        text_keys.clear();
        for row in &self.game_init_cores {
            bounded_text(&row.game_type, 64, "archive_game_type")?;
            if !text_keys.insert(row.game_type.as_str()) {
                return Err(SaveArchiveError::Invalid("archive_game_core_duplicate"));
            }
        }
        let mut garage_core_keys = HashSet::new();
        for row in &self.garage_cores {
            if !garage_core_keys.insert(row.garage_type) {
                return Err(SaveArchiveError::Invalid("archive_garage_core_duplicate"));
            }
        }

        let mut blueprint_ids = HashSet::new();
        for row in &self.blueprints {
            if row.blueprint_id <= 0
                || row.garage_mode < 0
                || row.native_data.len() > MAX_BLOB_BYTES
                || !blueprint_ids.insert(row.blueprint_id)
            {
                return Err(SaveArchiveError::Invalid("archive_blueprint"));
            }
        }
        let mut selected_modes = HashSet::new();
        for row in &self.selected_blueprints {
            if row.garage_mode < 0
                || !blueprint_ids.contains(&row.blueprint_id)
                || !selected_modes.insert(row.garage_mode)
            {
                return Err(SaveArchiveError::Invalid("archive_selected_blueprint"));
            }
        }
        if self
            .active_combat_blueprint
            .as_ref()
            .is_some_and(|row| !blueprint_ids.contains(&row.blueprint_id))
        {
            return Err(SaveArchiveError::Invalid("archive_active_blueprint"));
        }
        let mut starter_keys = HashSet::new();
        for row in &self.starter_blueprints {
            if !blueprint_ids.contains(&row.blueprint_id) || !starter_keys.insert(row.blueprint_id)
            {
                return Err(SaveArchiveError::Invalid("archive_starter_blueprint"));
            }
        }

        let mut guide_keys = HashSet::new();
        for row in &self.guides {
            if row.guide_id <= 0
                || !bit(row.started)
                || !bit(row.activated)
                || !bit(row.completed)
                || !guide_keys.insert(row.guide_id)
            {
                return Err(SaveArchiveError::Invalid("archive_guide"));
            }
            if row
                .start_text
                .as_deref()
                .is_some_and(|text| text.len() > 65_536)
                || row
                    .completion_text
                    .as_deref()
                    .is_some_and(|text| text.len() > 65_536)
            {
                return Err(SaveArchiveError::Invalid("archive_guide_text"));
            }
        }
        let mut stage_keys = HashSet::new();
        for row in &self.stage_completions {
            if row.stage_id <= 0
                || row.category < 0
                || row.stars < 0
                || !stage_keys.insert(row.stage_id)
            {
                return Err(SaveArchiveError::Invalid("archive_stage"));
            }
        }
        if self
            .entitlement
            .as_ref()
            .is_some_and(|row| !bit(row.all_catalog))
        {
            return Err(SaveArchiveError::Invalid("archive_entitlement"));
        }

        let mut owned_keys = HashSet::new();
        for row in &self.owned_items {
            bounded_text(&row.kind, 64, "archive_item_kind")?;
            if row.type_id <= 0
                || row.amount <= 0
                || !owned_keys.insert((row.kind.as_str(), row.type_id))
            {
                return Err(SaveArchiveError::Invalid("archive_owned_item"));
            }
        }
        let mut equipped_keys = HashSet::new();
        for row in &self.equipped_items {
            bounded_text(&row.kind, 64, "archive_item_kind")?;
            if row.slot < 0
                || row.type_id <= 0
                || !equipped_keys.insert((row.slot, row.kind.as_str()))
            {
                return Err(SaveArchiveError::Invalid("archive_equipped_item"));
            }
        }
        let mut currency_keys = HashSet::new();
        for row in &self.currencies {
            bounded_text(&row.currency, 64, "archive_currency")?;
            if row.balance < 0
                || !bit(row.unlimited)
                || !currency_keys.insert(row.currency.as_str())
            {
                return Err(SaveArchiveError::Invalid("archive_currency"));
            }
        }
        let mut gift_keys = HashSet::new();
        for row in &self.gift_purchases {
            bounded_text(&row.period_key, 64, "archive_gift_period")?;
            if row.purchased < 0 || !gift_keys.insert((row.gift_id, row.period_key.as_str())) {
                return Err(SaveArchiveError::Invalid("archive_gift_purchase"));
            }
        }
        if self
            .combat_emoji
            .as_ref()
            .is_some_and(|row| row.native_literal.len() > 65_536)
        {
            return Err(SaveArchiveError::Invalid("archive_combat_emoji"));
        }

        let mut party_map_names = HashSet::new();
        let mut party_map_ids = HashSet::new();
        for row in &self.party_maps {
            bounded_text(&row.name, 256, "archive_party_name")?;
            if row.map_id <= 0
                || row.scene_id < 0
                || row.blocks.len() > MAX_BLOB_BYTES
                || !party_map_names.insert(row.name.as_str())
                || !party_map_ids.insert(row.map_id)
            {
                return Err(SaveArchiveError::Invalid("archive_party_map"));
            }
        }
        let mut party_editor_ids = HashSet::new();
        for row in &self.party_editors {
            if row.party_id <= 0
                || bounded_text(&row.name, 256, "archive_party_name").is_err()
                || row.introduction.len() > 65_536
                || row.common_config.len() > 1_048_576
                || row.game_type_config.len() > 1_048_576
                || row.editor_match_type < 0
                || row.scene_type < 0
                || row.blocks.len() > MAX_BLOB_BYTES
                || row.items.len() > MAX_BLOB_BYTES
                || !party_editor_ids.insert(row.party_id)
            {
                return Err(SaveArchiveError::Invalid("archive_party_editor"));
            }
        }
        Ok(())
    }
}

fn bounded_text(value: &str, limit: usize, reason: &'static str) -> Result<(), SaveArchiveError> {
    if value.is_empty() || value.len() > limit {
        return Err(SaveArchiveError::Invalid(reason));
    }
    Ok(())
}

fn bit(value: i64) -> bool {
    value == 0 || value == 1
}

pub fn verify_bytes(data: &[u8]) -> Result<FullSave, SaveArchiveError> {
    if data.is_empty() || data.len() > MAX_COMPRESSED_BYTES {
        return Err(SaveArchiveError::Invalid("archive_size"));
    }
    let decoder = GzDecoder::new(data);
    let mut limited = decoder.take((MAX_JSON_BYTES + 1) as u64);
    let mut json = Vec::new();
    limited
        .read_to_end(&mut json)
        .map_err(|_| SaveArchiveError::Corrupt)?;
    if json.is_empty() || json.len() > MAX_JSON_BYTES {
        return Err(SaveArchiveError::Invalid("archive_json_size"));
    }
    let archive: FullSave =
        serde_json::from_slice(&json).map_err(|_| SaveArchiveError::Invalid("archive_json"))?;
    archive.validate()?;
    Ok(archive)
}

pub fn verify_path(path: &Path) -> Result<ArchiveSummary, SaveArchiveError> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_COMPRESSED_BYTES as u64 {
        return Err(SaveArchiveError::Invalid("archive_size"));
    }
    let data = fs::read(path)?;
    Ok(verify_bytes(&data)?.summary())
}

fn encode(archive: &FullSave) -> Result<Vec<u8>, SaveArchiveError> {
    archive.validate()?;
    let json =
        serde_json::to_vec(archive).map_err(|_| SaveArchiveError::Invalid("archive_json"))?;
    if json.len() > MAX_JSON_BYTES {
        return Err(SaveArchiveError::Invalid("archive_json_size"));
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json).map_err(|_| SaveArchiveError::Io)?;
    let bytes = encoder.finish().map_err(|_| SaveArchiveError::Io)?;
    if bytes.is_empty() || bytes.len() > MAX_COMPRESSED_BYTES {
        return Err(SaveArchiveError::Invalid("archive_size"));
    }
    // Export is not reported as successful unless its own bytes pass the same
    // strict reader used by import.
    verify_bytes(&bytes)?;
    Ok(bytes)
}

pub fn export_bytes(
    connection: &Connection,
    player: i64,
    now: i64,
) -> Result<Vec<u8>, SaveArchiveError> {
    let archive = read_archive(connection, player, now)?;
    encode(&archive)
}

pub fn read_archive(
    connection: &Connection,
    player: i64,
    created_at: i64,
) -> Result<FullSave, SaveArchiveError> {
    let row = connection
        .query_row(
            "SELECT name, play_seconds FROM players WHERE id = ?1",
            params![player],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .optional()?
        .ok_or(SaveArchiveError::NotFound)?;
    let game_settings = collect(
        connection,
        "SELECT name, value FROM player_game_settings WHERE player_id = ?1 ORDER BY name",
        player,
        |row| {
            Ok(GameSetting {
                name: row.get(0)?,
                value: row.get(1)?,
            })
        },
    )?;
    let game_init_cores = collect(
        connection,
        "SELECT game_type, block_type FROM player_game_init_cores WHERE player_id = ?1 ORDER BY game_type",
        player,
        |row| {
            Ok(GameInitCore {
                game_type: row.get(0)?,
                block_type: row.get(1)?,
            })
        },
    )?;
    let garage_cores = collect(
        connection,
        "SELECT garage_type, block_type FROM player_garage_cores WHERE player_id = ?1 ORDER BY garage_type",
        player,
        |row| {
            Ok(GarageCore {
                garage_type: row.get(0)?,
                block_type: row.get(1)?,
            })
        },
    )?;
    let blueprints = collect(
        connection,
        "SELECT blueprint_id, garage_mode, native_data, updated_at FROM player_blueprints WHERE player_id = ?1 ORDER BY blueprint_id",
        player,
        |row| {
            Ok(SaveBlueprint {
                blueprint_id: row.get(0)?,
                garage_mode: row.get(1)?,
                native_data: row.get(2)?,
                updated_at: row.get(3)?,
            })
        },
    )?;
    let selected_blueprints = collect(
        connection,
        "SELECT garage_mode, blueprint_id FROM player_selected_blueprints WHERE player_id = ?1 ORDER BY garage_mode",
        player,
        |row| {
            Ok(SelectedBlueprint {
                garage_mode: row.get(0)?,
                blueprint_id: row.get(1)?,
            })
        },
    )?;
    let active_combat_blueprint = connection
        .query_row(
            "SELECT blueprint_id FROM player_active_combat_blueprints WHERE player_id = ?1",
            params![player],
            |row| {
                Ok(ActiveCombatBlueprint {
                    blueprint_id: row.get(0)?,
                })
            },
        )
        .optional()?;
    let starter_blueprints = collect(
        connection,
        "SELECT blueprint_id FROM player_starter_blueprints WHERE player_id = ?1 ORDER BY blueprint_id",
        player,
        |row| {
            Ok(StarterBlueprint {
                blueprint_id: row.get(0)?,
            })
        },
    )?;
    let guides = collect(
        connection,
        "SELECT guide_id, started, activated, completed, start_text, completion_text FROM player_guides WHERE player_id = ?1 ORDER BY guide_id",
        player,
        |row| {
            Ok(GuideProgress {
                guide_id: row.get(0)?,
                started: row.get(1)?,
                activated: row.get(2)?,
                completed: row.get(3)?,
                start_text: row.get(4)?,
                completion_text: row.get(5)?,
            })
        },
    )?;
    let stage_completions = collect(
        connection,
        "SELECT stage_id, category, stars FROM player_stage_completions WHERE player_id = ?1 ORDER BY stage_id",
        player,
        |row| {
            Ok(StageCompletion {
                stage_id: row.get(0)?,
                category: row.get(1)?,
                stars: row.get(2)?,
            })
        },
    )?;
    let entitlement = connection
        .query_row(
            "SELECT all_catalog FROM player_entitlements WHERE player_id = ?1",
            params![player],
            |row| {
                Ok(Entitlement {
                    all_catalog: row.get(0)?,
                })
            },
        )
        .optional()?;
    let owned_items = collect(
        connection,
        "SELECT kind, type_id, amount FROM player_owned_items WHERE player_id = ?1 ORDER BY kind, type_id",
        player,
        |row| {
            Ok(OwnedItem {
                kind: row.get(0)?,
                type_id: row.get(1)?,
                amount: row.get(2)?,
            })
        },
    )?;
    let equipped_items = collect(
        connection,
        "SELECT slot, kind, type_id FROM player_equipped_items WHERE player_id = ?1 ORDER BY slot, kind",
        player,
        |row| {
            Ok(EquippedItem {
                slot: row.get(0)?,
                kind: row.get(1)?,
                type_id: row.get(2)?,
            })
        },
    )?;
    let currencies = collect(
        connection,
        "SELECT currency, balance, unlimited FROM player_currency_accounts WHERE player_id = ?1 ORDER BY currency",
        player,
        |row| {
            Ok(CurrencyAccount {
                currency: row.get(0)?,
                balance: row.get(1)?,
                unlimited: row.get(2)?,
            })
        },
    )?;
    let gift_purchases = collect(
        connection,
        "SELECT gift_id, period_key, purchased FROM player_gift_purchases WHERE player_id = ?1 ORDER BY gift_id, period_key",
        player,
        |row| {
            Ok(GiftPurchase {
                gift_id: row.get(0)?,
                period_key: row.get(1)?,
                purchased: row.get(2)?,
            })
        },
    )?;
    let combat_emoji = connection
        .query_row(
            "SELECT native_literal FROM player_combat_emoji WHERE player_id = ?1",
            params![player],
            |row| {
                Ok(CombatEmoji {
                    native_literal: row.get(0)?,
                })
            },
        )
        .optional()?;
    let party_maps = collect(
        connection,
        "SELECT id, name, scene_id, blocks, created_at, updated_at FROM party_maps WHERE owner_player_id = ?1 ORDER BY name",
        player,
        |row| {
            Ok(PartyMap {
                map_id: row.get(0)?,
                name: row.get(1)?,
                scene_id: row.get(2)?,
                blocks: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        },
    )?;
    let party_editors = collect(
        connection,
        "SELECT party_id, name, introduction, common_config, game_type_config, editor_match_type, scene_type, blocks, items, created_at, updated_at FROM party_editors WHERE owner_player_id = ?1 ORDER BY party_id",
        player,
        |row| {
            Ok(PartyEditor {
                party_id: row.get(0)?,
                name: row.get(1)?,
                introduction: row.get(2)?,
                common_config: row.get(3)?,
                game_type_config: row.get(4)?,
                editor_match_type: row.get(5)?,
                scene_type: row.get(6)?,
                blocks: row.get(7)?,
                items: row.get(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        },
    )?;

    Ok(FullSave {
        format: FORMAT.to_owned(),
        version: VERSION,
        created_at,
        source: SaveSource {
            player_id: player,
            name: row.0,
        },
        stats: SaveStats {
            play_seconds: row.1,
        },
        game_settings,
        game_init_cores,
        garage_cores,
        blueprints,
        selected_blueprints,
        active_combat_blueprint,
        starter_blueprints,
        guides,
        stage_completions,
        entitlement,
        owned_items,
        equipped_items,
        currencies,
        gift_purchases,
        combat_emoji,
        party_maps,
        party_editors,
    })
}

fn collect<T>(
    connection: &Connection,
    sql: &str,
    player: i64,
    mut map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, SaveArchiveError> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params![player], |row| map(row))?;
    let mut output = Vec::new();
    for row in rows {
        output.push(row?);
    }
    Ok(output)
}

pub fn rollback_root(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(ROLLBACK_DIRECTORY)
}

pub fn apply_bytes(
    connection: &mut Connection,
    target_player: i64,
    data: &[u8],
    rollback_root: &Path,
    actor: &str,
    role: &str,
    now: i64,
) -> Result<ApplyResult, SaveArchiveError> {
    let archive = verify_bytes(data)?;
    apply_archive(
        connection,
        target_player,
        &archive,
        Some(rollback_root),
        actor,
        role,
        now,
    )
}

fn apply_archive(
    connection: &mut Connection,
    target_player: i64,
    archive: &FullSave,
    rollback_root: Option<&Path>,
    actor: &str,
    role: &str,
    now: i64,
) -> Result<ApplyResult, SaveArchiveError> {
    archive.validate()?;
    if archive.source.player_id != target_player {
        return Err(SaveArchiveError::TargetMismatch);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM players WHERE id = ?1)",
        params![target_player],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(SaveArchiveError::NotFound);
    }
    for editor in &archive.party_editors {
        let owner: Option<i64> = transaction
            .query_row(
                "SELECT owner_player_id FROM party_editors WHERE party_id = ?1",
                params![editor.party_id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.is_some_and(|owner| owner != target_player) {
            return Err(SaveArchiveError::Conflict("archive_party_owned_by_other"));
        }
    }
    for map in &archive.party_maps {
        let owner: Option<i64> = transaction
            .query_row(
                "SELECT owner_player_id FROM party_maps WHERE id = ?1",
                params![map.map_id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.is_some_and(|owner| owner != target_player) {
            return Err(SaveArchiveError::Conflict("archive_map_owned_by_other"));
        }
    }

    let rollback_file = if let Some(root) = rollback_root {
        let before = read_archive(&transaction, target_player, now)?;
        let bytes = encode(&before)?;
        Some(write_rollback(root, target_player, now, &bytes)?)
    } else {
        None
    };

    replace_player_save(&transaction, target_player, archive)?;
    let after = read_archive(&transaction, target_player, now)?;
    if !same_save_content(&after, archive) {
        return Err(SaveArchiveError::VerifyMismatch);
    }
    let summary = archive.summary();
    crate::admin_store::audit(
        &transaction,
        actor,
        role,
        if rollback_file.is_some() {
            "player.save_import"
        } else {
            "player.save_undo"
        },
        &format!("player:{target_player}"),
        &json!({
            "source_player_id": archive.source.player_id,
            "blueprints": summary.blueprints,
            "party_maps": summary.party_maps,
            "party_editors": summary.party_editors,
            "rollback": &rollback_file,
        }),
        now,
    )
    .map_err(|_| SaveArchiveError::Audit)?;
    transaction.commit()?;
    Ok(ApplyResult {
        player_id: target_player,
        rollback_file,
        summary,
    })
}

fn same_save_content(left: &FullSave, right: &FullSave) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    left.created_at = 0;
    right.created_at = 0;
    left.source.name.clear();
    right.source.name.clear();
    left == right
}

fn replace_player_save(
    transaction: &rusqlite::Transaction<'_>,
    player: i64,
    archive: &FullSave,
) -> Result<(), SaveArchiveError> {
    for statement in [
        "DELETE FROM player_selected_blueprints WHERE player_id = ?1",
        "DELETE FROM player_active_combat_blueprints WHERE player_id = ?1",
        "DELETE FROM player_starter_blueprints WHERE player_id = ?1",
        "DELETE FROM player_equipped_items WHERE player_id = ?1",
        "DELETE FROM player_owned_items WHERE player_id = ?1",
        "DELETE FROM player_blueprints WHERE player_id = ?1",
        "DELETE FROM player_guides WHERE player_id = ?1",
        "DELETE FROM player_stage_completions WHERE player_id = ?1",
        "DELETE FROM player_entitlements WHERE player_id = ?1",
        "DELETE FROM player_currency_accounts WHERE player_id = ?1",
        "DELETE FROM player_gift_purchases WHERE player_id = ?1",
        "DELETE FROM player_combat_emoji WHERE player_id = ?1",
        "DELETE FROM player_game_settings WHERE player_id = ?1",
        "DELETE FROM player_game_init_cores WHERE player_id = ?1",
        "DELETE FROM player_garage_cores WHERE player_id = ?1",
        "DELETE FROM party_maps WHERE owner_player_id = ?1",
        "DELETE FROM party_editors WHERE owner_player_id = ?1",
    ] {
        transaction.execute(statement, params![player])?;
    }
    transaction.execute(
        "UPDATE players SET play_seconds = ?2 WHERE id = ?1",
        params![player, archive.stats.play_seconds],
    )?;

    for row in &archive.blueprints {
        transaction.execute(
            "INSERT INTO player_blueprints
                 (player_id, blueprint_id, garage_mode, native_data, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                player,
                row.blueprint_id,
                row.garage_mode,
                row.native_data,
                row.updated_at
            ],
        )?;
    }
    for row in &archive.selected_blueprints {
        transaction.execute(
            "INSERT INTO player_selected_blueprints
                 (player_id, garage_mode, blueprint_id)
             VALUES (?1, ?2, ?3)",
            params![player, row.garage_mode, row.blueprint_id],
        )?;
    }
    if let Some(row) = &archive.active_combat_blueprint {
        transaction.execute(
            "INSERT INTO player_active_combat_blueprints (player_id, blueprint_id)
             VALUES (?1, ?2)",
            params![player, row.blueprint_id],
        )?;
    }
    for row in &archive.starter_blueprints {
        transaction.execute(
            "INSERT INTO player_starter_blueprints (player_id, blueprint_id)
             VALUES (?1, ?2)",
            params![player, row.blueprint_id],
        )?;
    }
    for row in &archive.game_settings {
        transaction.execute(
            "INSERT INTO player_game_settings (player_id, name, value)
             VALUES (?1, ?2, ?3)",
            params![player, row.name, row.value],
        )?;
    }
    for row in &archive.game_init_cores {
        transaction.execute(
            "INSERT INTO player_game_init_cores (player_id, game_type, block_type)
             VALUES (?1, ?2, ?3)",
            params![player, row.game_type, row.block_type],
        )?;
    }
    for row in &archive.garage_cores {
        transaction.execute(
            "INSERT INTO player_garage_cores (player_id, garage_type, block_type)
             VALUES (?1, ?2, ?3)",
            params![player, row.garage_type, row.block_type],
        )?;
    }
    for row in &archive.guides {
        transaction.execute(
            "INSERT INTO player_guides
                 (player_id, guide_id, started, activated, completed,
                  start_text, completion_text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                player,
                row.guide_id,
                row.started,
                row.activated,
                row.completed,
                row.start_text,
                row.completion_text
            ],
        )?;
    }
    for row in &archive.stage_completions {
        transaction.execute(
            "INSERT INTO player_stage_completions
                 (player_id, stage_id, category, stars)
             VALUES (?1, ?2, ?3, ?4)",
            params![player, row.stage_id, row.category, row.stars],
        )?;
    }
    if let Some(row) = &archive.entitlement {
        transaction.execute(
            "INSERT INTO player_entitlements (player_id, all_catalog)
             VALUES (?1, ?2)",
            params![player, row.all_catalog],
        )?;
    }
    for row in &archive.owned_items {
        transaction.execute(
            "INSERT INTO player_owned_items (player_id, kind, type_id, amount)
             VALUES (?1, ?2, ?3, ?4)",
            params![player, row.kind, row.type_id, row.amount],
        )?;
    }
    for row in &archive.equipped_items {
        transaction.execute(
            "INSERT INTO player_equipped_items (player_id, slot, kind, type_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![player, row.slot, row.kind, row.type_id],
        )?;
    }
    for row in &archive.currencies {
        transaction.execute(
            "INSERT INTO player_currency_accounts
                 (player_id, currency, balance, unlimited)
             VALUES (?1, ?2, ?3, ?4)",
            params![player, row.currency, row.balance, row.unlimited],
        )?;
    }
    for row in &archive.gift_purchases {
        transaction.execute(
            "INSERT INTO player_gift_purchases
                 (player_id, gift_id, period_key, purchased)
             VALUES (?1, ?2, ?3, ?4)",
            params![player, row.gift_id, row.period_key, row.purchased],
        )?;
    }
    if let Some(row) = &archive.combat_emoji {
        transaction.execute(
            "INSERT INTO player_combat_emoji (player_id, native_literal)
             VALUES (?1, ?2)",
            params![player, row.native_literal],
        )?;
    }
    for row in &archive.party_maps {
        transaction.execute(
            "INSERT INTO party_maps
                 (id, owner_player_id, name, scene_id, blocks, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                row.map_id,
                player,
                row.name,
                row.scene_id,
                row.blocks,
                row.created_at,
                row.updated_at,
            ],
        )?;
    }
    for row in &archive.party_editors {
        transaction.execute(
            "INSERT INTO party_editors
                 (party_id, owner_player_id, name, introduction, common_config,
                  game_type_config, editor_match_type, scene_type, blocks, items,
                  created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                row.party_id,
                player,
                row.name,
                row.introduction,
                row.common_config,
                row.game_type_config,
                row.editor_match_type,
                row.scene_type,
                row.blocks,
                row.items,
                row.created_at,
                row.updated_at
            ],
        )?;
    }
    Ok(())
}

fn write_rollback(
    root: &Path,
    player: i64,
    now: i64,
    bytes: &[u8],
) -> Result<String, SaveArchiveError> {
    fs::create_dir_all(root)?;
    for sequence in 0..1000_u16 {
        let name = format!("player-{player}-{now:020}-{sequence:03}.wxsave");
        let destination = root.join(&name);
        let temporary = root.join(format!(".{name}.{}.tmp", std::process::id()));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(SaveArchiveError::Io),
        };
        let written = (|| -> Result<(), SaveArchiveError> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(error) = written {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).is_err() {
                let _ = fs::remove_file(&temporary);
                return Err(SaveArchiveError::Io);
            }
        }
        if fs::rename(&temporary, &destination).is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(SaveArchiveError::Io);
        }
        return Ok(name);
    }
    Err(SaveArchiveError::RollbackMissing)
}

pub fn latest_rollback(root: &Path, player: i64) -> Result<Option<PathBuf>, SaveArchiveError> {
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(SaveArchiveError::Io),
    };
    if !metadata.is_dir() {
        return Err(SaveArchiveError::Io);
    }
    let canonical_root = fs::canonicalize(root).map_err(|_| SaveArchiveError::Io)?;
    let prefix = format!("player-{player}-");
    let mut latest: Option<(String, PathBuf)> = None;
    for entry in fs::read_dir(&canonical_root).map_err(|_| SaveArchiveError::Io)? {
        let entry = entry.map_err(|_| SaveArchiveError::Io)?;
        let file_type = entry.file_type().map_err(|_| SaveArchiveError::Io)?;
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".wxsave") {
            continue;
        }
        let path = entry.path();
        let canonical = fs::canonicalize(&path).map_err(|_| SaveArchiveError::Io)?;
        if canonical.parent() != Some(canonical_root.as_path()) {
            continue;
        }
        if latest
            .as_ref()
            .is_none_or(|(current, _)| name > current.as_str())
        {
            latest = Some((name.to_owned(), canonical));
        }
    }
    Ok(latest.map(|(_, path)| path))
}

pub fn latest_rollback_info(
    root: &Path,
    player: i64,
) -> Result<Option<RollbackInfo>, SaveArchiveError> {
    let Some(path) = latest_rollback(root, player)? else {
        return Ok(None);
    };
    let metadata = fs::metadata(&path)?;
    if metadata.len() == 0 || metadata.len() > MAX_COMPRESSED_BYTES as u64 {
        return Err(SaveArchiveError::Invalid("archive_size"));
    }
    let data = fs::read(&path)?;
    let archive = verify_bytes(&data)?;
    if archive.source.player_id != player {
        return Err(SaveArchiveError::TargetMismatch);
    }
    Ok(Some(RollbackInfo {
        file: path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(SaveArchiveError::Io)?
            .to_owned(),
        bytes: metadata.len(),
        summary: archive.summary(),
    }))
}

pub fn undo_latest(
    connection: &mut Connection,
    player: i64,
    rollback_root: &Path,
    actor: &str,
    role: &str,
    now: i64,
) -> Result<UndoResult, SaveArchiveError> {
    let path = latest_rollback(rollback_root, player)?.ok_or(SaveArchiveError::RollbackMissing)?;
    let metadata = fs::metadata(&path)?;
    if metadata.len() == 0 || metadata.len() > MAX_COMPRESSED_BYTES as u64 {
        return Err(SaveArchiveError::Invalid("archive_size"));
    }
    let data = fs::read(&path)?;
    let archive = verify_bytes(&data)?;
    if archive.source.player_id != player {
        return Err(SaveArchiveError::TargetMismatch);
    }
    let summary = archive.summary();
    apply_archive(connection, player, &archive, None, actor, role, now)?;
    Ok(UndoResult {
        player_id: player,
        restored_file: path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(SaveArchiveError::Io)?
            .to_owned(),
        summary,
    })
}


