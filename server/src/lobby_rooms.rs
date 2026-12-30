//! Player-visible lobby rooms and their cross-process join state.
//!
//! The admin HTTP listener and the game listener are separate processes. Room
//! membership, online marks and pending joins therefore live in the same
//! SQLite file as the player store instead of in process-local maps.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::arena::combat::CombatCatalog;
use crate::players::{PlayerId, PlayerStoreError};
use crate::trial_messages::BlueprintData;

pub const LOBBY_ROOM_ID: u64 = 1;
pub const INFINITE_ROOM_ID: u64 = 2;
pub const OCCUPY_ROOM_ID: u64 = 3;
pub const TEAM_ROOM_ID: u64 = 4;
pub const PARTY_CREATIVE_ROOM_ID: u64 = 5;
pub const PARTY_CREATIVE_TWO_ROOM_ID: u64 = 6;
pub const FOOTBALL_ROOM_ID: u64 = 7;
pub const RACE_ROOM_ID: u64 = 8;
pub const BUILDER_ROOM_ID: u64 = 9;
pub const IO_ROOM_ID: u64 = 10;
pub const SURVIVE_ROOM_ID: u64 = 11;
pub const FIERCE_HUNT_ROOM_ID: u64 = 12;
pub const ROGUE_ROOM_ID: u64 = 13;
pub const LOAD_LIMIT: u32 = 100;
pub const LOBBY_SCENE_ID: u64 = 357;
pub const SOCIAL_PARTY_MATCH_TYPE: u16 = 3002;
pub const SOCIAL_PARTY_SCENE: u16 = 162;
pub const ONLINE_ROOM_TTL_SECS: u64 = 120;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LobbyRoom {
    pub id: u64,
    pub name: &'static str,
    pub mode_name: &'static str,
    pub match_type: u16,
    pub scene_id: u64,
    /// `None` means the room has no player-count limit.
    pub capacity: Option<usize>,
    pub load_limit: u32,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LobbyRoomStatus {
    pub id: u64,
    pub name: &'static str,
    pub match_type: u16,
    pub mode_name: &'static str,
    pub scene_id: u64,
    pub players: usize,
    pub capacity: Option<usize>,
    pub load_limit: u32,
    pub running: bool,
}

/// The room state the native custom-room panel consumes. Watchers are kept
/// separate from `members` so the watch seat never consumes a player slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LobbyRoomSnapshot {
    pub room: LobbyRoom,
    pub owner: u64,
    pub members: Vec<u64>,
    pub watchers: Vec<u64>,
    pub room_settings: Vec<(String, String)>,
    pub ban_type_ids: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlineProviderState {
    pub provider_id: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OnlineRoomSummary {
    pub room_id: u64,
    pub mode: u16,
    pub map_id: u64,
    pub members: usize,
    pub capacity: usize,
    pub public: bool,
    pub source: String,
}

fn random_token(prefix: &str) -> Result<String, PlayerStoreError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| PlayerStoreError::Random)?;
    let mut token = String::with_capacity(prefix.len() + bytes.len() * 2);
    token.push_str(prefix);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        token.push(HEX[(byte >> 4) as usize] as char);
        token.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(token)
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// The original 602 custom-room defaults carry `enable_ob=forbid`, which
/// hides the native watch seat even though 602 exposes five original watcher
/// slots. Only 602 is normalized; every other mode keeps the client's values.
fn normalize_room_settings(
    match_type: u16,
    settings: &[(String, String)],
) -> Vec<(String, String)> {
    let locked = settings
        .iter()
        .any(|(key, value)| key == "password_hash" && !value.is_empty());
    let mut normalized: Vec<_> = settings
        .iter()
        .filter(|(key, _)| !key.starts_with("password_"))
        .cloned()
        .collect();
    if locked {
        normalized.push(("password_required".to_owned(), "1".to_owned()));
    }
    if match_type != 602 {
        return normalized;
    }
    let mut found = false;
    for (key, value) in &mut normalized {
        if key == "enable_ob" {
            *value = "normal".to_string();
            found = true;
        }
    }
    if !found {
        normalized.push(("enable_ob".to_string(), "normal".to_string()));
    }
    normalized
}

fn custom_mode_name(match_type: u16) -> &'static str {
    if match_type == crate::identity::modes::race::RACE_CUSTOM_MATCH_TYPE {
        "竞速"
    } else {
        "占点"
    }
}

/// Built-in rooms. Every room has no player-count cap so anyone can join; the
/// only gate is the shared 100-unit blueprint load limit.
pub fn default_rooms() -> Vec<LobbyRoom> {
    let created_at = now_seconds();
    // Each category room resolves its preview scene from the recovered
    // `info_match` table. A room whose scene row is absent would list an entry
    // the player can never enter, so `private_match_scene` is the only source of
    // truth used here.
    let room = |id: u64, name: &'static str, mode_name: &'static str, match_type: u16| LobbyRoom {
        id,
        name,
        mode_name,
        match_type,
        scene_id: crate::arena_messages::private_match_scene(match_type).map_or(0, u64::from),
        capacity: None,
        load_limit: LOAD_LIMIT,
        created_at,
    };
    vec![
        LobbyRoom {
            id: LOBBY_ROOM_ID,
            name: "联机大厅",
            mode_name: "派对",
            match_type: 0,
            scene_id: u64::from(SOCIAL_PARTY_SCENE),
            capacity: None,
            load_limit: LOAD_LIMIT,
            created_at,
        },
        room(INFINITE_ROOM_ID, "无限擂台", "无限擂台", 700),
        room(OCCUPY_ROOM_ID, "占领模式", "占领", 600),
        room(TEAM_ROOM_ID, "团队竞技", "团队", 1102),
        room(PARTY_CREATIVE_ROOM_ID, "派对创造·自由造图", "派对创造", 300),
        room(
            PARTY_CREATIVE_TWO_ROOM_ID,
            "派对创造·自由造图 2",
            "派对创造",
            301,
        ),
        room(FOOTBALL_ROOM_ID, "足球", "足球", 2000),
        room(RACE_ROOM_ID, "竞速", "竞速", 1001),
        room(BUILDER_ROOM_ID, "建造", "建造", 900),
        room(IO_ROOM_ID, "IO", "IO", 100),
        room(SURVIVE_ROOM_ID, "存活", "存活", 500),
        room(FIERCE_HUNT_ROOM_ID, "激斗猎场", "激斗猎场", 1103),
        room(ROGUE_ROOM_ID, "盗贼", "盗贼", 1111),
    ]
}

pub fn find_room(id: u64) -> Option<LobbyRoom> {
    default_rooms().into_iter().find(|room| room.id == id)
}

pub fn room_for_match_type(match_type: u16) -> Option<LobbyRoom> {
    default_rooms()
        .into_iter()
        .find(|room| room.match_type == match_type)
}

/// Rounded blueprint mass as the room's load value. `plan_mass` already uses
/// the catalog's per-block mass rows and keeps the recovered reference value
/// for block types the catalog cannot price.
pub fn blueprint_load(combat: &CombatCatalog, plan: &BlueprintData) -> u32 {
    crate::arena_messages::plan_mass(combat, plan)
        .round()
        .clamp(0.0, u32::MAX as f32) as u32
}

/// SQLite-backed room membership and pending-target state.
pub struct LobbyStore {
    connection: Connection,
}

impl LobbyStore {
    /// Replace the owner-editable room settings while preserving the password
    /// verifier and the internal selected-circuit key. Race settings therefore
    /// cannot overwrite or clear the independent password work.
    pub fn replace_custom_room_settings(
        &self,
        room_id: u64,
        owner: PlayerId,
        match_type: u16,
        room_settings: &[(String, String)],
    ) -> Result<bool, PlayerStoreError> {
        let stored: Option<(i64, i64, String)> = self
            .connection
            .query_row(
                "SELECT owner_id, match_type, room_settings FROM lobby_custom_rooms
                 WHERE room_id = ?1 AND match_type <> 0",
                params![room_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        let Some((owner_id, stored_match_type, stored_settings)) = stored else {
            return Ok(false);
        };
        if owner_id != owner.get() || stored_match_type != i64::from(match_type) {
            return Ok(false);
        }
        let current = serde_json::from_str::<Vec<(String, String)>>(&stored_settings)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        let mut merged: Vec<_> = room_settings
            .iter()
            .filter(|(key, _)| !key.starts_with("password_"))
            .cloned()
            .collect();
        merged.extend(
            current
                .iter()
                .filter(|(key, _)| key.starts_with("password_"))
                .cloned(),
        );
        if !merged
            .iter()
            .any(|(key, _)| key == crate::identity::modes::race::RACE_CIRCUIT_SETTING)
            && let Some((_, circuit_id)) = current
                .iter()
                .find(|(key, _)| key == crate::identity::modes::race::RACE_CIRCUIT_SETTING)
        {
            merged.push((
                crate::identity::modes::race::RACE_CIRCUIT_SETTING.to_owned(),
                circuit_id.clone(),
            ));
        }
        let settings = serde_json::to_string(&merged)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        let updated = self
            .connection
            .execute(
                "UPDATE lobby_custom_rooms SET room_settings = ?2
                 WHERE room_id = ?1 AND owner_id = ?3",
                params![room_id as i64, settings, owner.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(updated == 1)
    }

    pub fn open(path: &Path) -> Result<Self, PlayerStoreError> {
        let connection = Connection::open(path).map_err(PlayerStoreError::Storage)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(PlayerStoreError::Storage)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS lobby_room_members (
                     player_id INTEGER PRIMARY KEY,
                     room_id   INTEGER NOT NULL,
                     ticket    BLOB NOT NULL CHECK (length(ticket) = 32),
                     joined_at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS lobby_room_members_by_room
                     ON lobby_room_members (room_id);
                 CREATE TABLE IF NOT EXISTS lobby_pending_joins (
                     player_id INTEGER PRIMARY KEY,
                     room_id   INTEGER NOT NULL,
                     created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS lobby_room_watchers (
                     player_id INTEGER PRIMARY KEY,
                     room_id   INTEGER NOT NULL,
                     joined_at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS lobby_room_watchers_by_room
                     ON lobby_room_watchers (room_id);
                 CREATE TABLE IF NOT EXISTS lobby_custom_rooms (
                     room_id         INTEGER PRIMARY KEY,
                     owner_id        INTEGER NOT NULL,
                     match_type      INTEGER NOT NULL,
                     scene_id        INTEGER NOT NULL,
                     max_player_num  INTEGER NOT NULL,
                     room_settings   TEXT NOT NULL,
                     ban_type_ids    TEXT NOT NULL,
                     created_at      INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS lobby_room_ready (
                     player_id INTEGER PRIMARY KEY,
                     ready     INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS lobby_room_seats (
                     player_id INTEGER PRIMARY KEY,
                     seat      INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS lobby_online_players (
                     player_id INTEGER PRIMARY KEY,
                     last_seen INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS online_provider (
                     singleton   INTEGER PRIMARY KEY CHECK (singleton = 1),
                     provider_id TEXT NOT NULL,
                     enabled     INTEGER NOT NULL DEFAULT 0,
                     created_at  INTEGER NOT NULL,
                     updated_at  INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS online_room_meta (
                     room_id    INTEGER PRIMARY KEY,
                     provider_id TEXT NOT NULL,
                     source     TEXT NOT NULL CHECK (source IN ('local', 'server')),
                     is_public  INTEGER NOT NULL DEFAULT 0,
                     expires_at INTEGER NOT NULL DEFAULT 0,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS online_room_meta_public
                     ON online_room_meta (is_public, expires_at);
                 CREATE TABLE IF NOT EXISTS online_directory (
                     provider_id TEXT NOT NULL,
                     room_id     INTEGER NOT NULL,
                     source      TEXT NOT NULL CHECK (source IN ('local', 'server')),
                     mode        INTEGER NOT NULL,
                     map_id      INTEGER NOT NULL,
                     capacity    INTEGER NOT NULL,
                     members     INTEGER NOT NULL,
                     expires_at  INTEGER NOT NULL,
                     updated_at  INTEGER NOT NULL,
                     PRIMARY KEY (provider_id, room_id)
                 );
                 CREATE INDEX IF NOT EXISTS online_directory_live
                     ON online_directory (expires_at, mode);
                 CREATE TABLE IF NOT EXISTS online_room_sessions (
                     session TEXT PRIMARY KEY,
                     room_id INTEGER NOT NULL,
                     actor_id INTEGER NOT NULL,
                     native_id INTEGER NOT NULL,
                     source TEXT NOT NULL,
                     server_id TEXT NOT NULL,
                     expires_at INTEGER NOT NULL,
                     UNIQUE(room_id, native_id)
                 );
                 CREATE INDEX IF NOT EXISTS online_room_sessions_room
                     ON online_room_sessions(room_id);
                 CREATE TABLE IF NOT EXISTS online_room_capabilities (
                     room_id INTEGER PRIMARY KEY,
                     required TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS online_guest_roles (
                     player_id INTEGER PRIMARY KEY,
                     session TEXT NOT NULL UNIQUE,
                     authenticated INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE IF NOT EXISTS online_guest_profiles (
                     session TEXT PRIMARY KEY,
                     display_name TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS online_guest_profile_snapshots (
                     session TEXT PRIMARY KEY,
                     payload TEXT NOT NULL,
                     applied INTEGER NOT NULL DEFAULT 0
                 );
                 ",
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(Self { connection })
    }

    pub fn online_provider_state(&self) -> Result<OnlineProviderState, PlayerStoreError> {
        let now = now_seconds();
        let generated = random_token("lp_")?;
        self.connection
            .execute(
                "INSERT OR IGNORE INTO online_provider
                 (singleton, provider_id, enabled, created_at, updated_at)
                 VALUES (1, ?1, 0, ?2, ?2)",
                params![generated, now as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .query_row(
                "SELECT provider_id, enabled FROM online_provider WHERE singleton = 1",
                [],
                |row| {
                    Ok(OnlineProviderState {
                        provider_id: row.get(0)?,
                        enabled: row.get::<_, i64>(1)? != 0,
                    })
                },
            )
            .map_err(PlayerStoreError::Storage)
    }

    pub fn set_online_provider_enabled(
        &self,
        enabled: bool,
    ) -> Result<OnlineProviderState, PlayerStoreError> {
        let state = self.online_provider_state()?;
        let now = now_seconds();
        self.connection
            .execute(
                "UPDATE online_provider SET enabled = ?1, updated_at = ?2 WHERE singleton = 1",
                params![if enabled { 1_i64 } else { 0_i64 }, now as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        if !enabled {
            self.connection
                .execute(
                    "DELETE FROM online_directory WHERE provider_id = ?1",
                    params![state.provider_id],
                )
                .map_err(PlayerStoreError::Storage)?;
            self.connection
                .execute(
                    "UPDATE online_room_meta
                     SET is_public = 0, expires_at = 0, updated_at = ?2
                     WHERE provider_id = ?1",
                    params![state.provider_id, now as i64],
                )
                .map_err(PlayerStoreError::Storage)?;
        }
        Ok(OnlineProviderState {
            provider_id: state.provider_id,
            enabled,
        })
    }

    pub fn set_online_room_public(
        &self,
        room_id: u64,
        public: bool,
        ttl_secs: u64,
    ) -> Result<bool, PlayerStoreError> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.connection,
            rusqlite::TransactionBehavior::Immediate,
        ).map_err(PlayerStoreError::Storage)?;
        let exists: Option<i64> = self
            .connection
            .query_row(
                "SELECT 1 FROM online_room_meta WHERE room_id = ?1",
                params![room_id as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        if exists.is_none() {
            return Ok(false);
        }
        if public {
            let enabled: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM online_provider WHERE singleton=1 AND enabled<>0)",
                [], |row| row.get(0),
            ).map_err(PlayerStoreError::Storage)?;
            if !enabled { return Ok(false); }
        }
        let now = now_seconds();
        let expires_at = if public {
            now.saturating_add(ttl_secs.max(1))
        } else {
            0
        };
        self.connection
            .execute(
                "UPDATE online_room_meta
                 SET is_public = ?2, expires_at = ?3, updated_at = ?4
                 WHERE room_id = ?1",
                params![
                    room_id as i64,
                    if public { 1_i64 } else { 0_i64 },
                    expires_at as i64,
                    now as i64
                ],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.sync_online_room(room_id)?;
        tx.commit().map_err(PlayerStoreError::Storage)?;
        Ok(true)
    }

    /// Extend an existing publication without undoing a concurrent withdrawal.
    pub fn renew_online_room_public(
        &self,
        room_id: u64,
        ttl_secs: u64,
    ) -> Result<bool, PlayerStoreError> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.connection,
            rusqlite::TransactionBehavior::Immediate,
        ).map_err(PlayerStoreError::Storage)?;
        let now = now_seconds();
        let updated = tx.execute(
            "UPDATE online_room_meta SET expires_at=?2,updated_at=?3
             WHERE room_id=?1 AND is_public<>0
               AND EXISTS(SELECT 1 FROM online_provider WHERE singleton=1 AND enabled<>0)
               AND EXISTS(SELECT 1 FROM online_room_sessions WHERE room_id=?1 AND expires_at>?3)",
            params![room_id as i64, now.saturating_add(ttl_secs.max(1)) as i64, now as i64],
        ).map_err(PlayerStoreError::Storage)?;
        if updated == 0 { return Ok(false); }
        self.sync_online_room(room_id)?;
        tx.commit().map_err(PlayerStoreError::Storage)?;
        Ok(true)
    }

    fn sync_online_room(&self, room_id: u64) -> Result<(), PlayerStoreError> {
        let meta: Option<(String, String, i64, i64)> = self
            .connection
            .query_row(
                "SELECT provider_id, source, is_public, expires_at
                 FROM online_room_meta WHERE room_id = ?1",
                params![room_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        let Some((provider_id, source, is_public, expires_at)) = meta else {
            return Ok(());
        };
        let room: Option<(i64, i64, i64)> = self
            .connection
            .query_row(
                "SELECT match_type, scene_id, max_player_num
                 FROM lobby_custom_rooms
                 WHERE room_id = ?1 AND match_type <> 0",
                params![room_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        let Some((mode, map_id, capacity)) = room else {
            self.connection
                .execute(
                    "DELETE FROM online_directory WHERE provider_id = ?1 AND room_id = ?2",
                    params![provider_id, room_id as i64],
                )
                .map_err(PlayerStoreError::Storage)?;
            self.connection
                .execute(
                    "DELETE FROM online_room_meta WHERE provider_id = ?1 AND room_id = ?2",
                    params![provider_id, room_id as i64],
                )
                .map_err(PlayerStoreError::Storage)?;
            return Ok(());
        };
        let members: i64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM (
                     SELECT player_id AS id FROM lobby_room_members WHERE room_id = ?1
                     UNION
                     SELECT native_id AS id FROM online_room_sessions
                     WHERE room_id = ?1 AND expires_at > ?2
                 )",
                params![room_id as i64, now_seconds() as i64],
                |row| row.get(0),
            )
            .map_err(PlayerStoreError::Storage)?;
        let now = now_seconds();
        let live_public = is_public != 0 && expires_at > 0 && expires_at as u64 > now;
        if live_public {
            self.connection
                .execute(
                    "INSERT INTO online_directory
                     (provider_id, room_id, source, mode, map_id, capacity, members, expires_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(provider_id, room_id) DO UPDATE SET
                         source = excluded.source,
                         mode = excluded.mode,
                         map_id = excluded.map_id,
                         capacity = excluded.capacity,
                         members = excluded.members,
                         expires_at = excluded.expires_at,
                         updated_at = excluded.updated_at",
                    params![
                        provider_id,
                        room_id as i64,
                        source,
                        mode,
                        map_id,
                        capacity.max(1),
                        members.max(0),
                        expires_at,
                        now as i64
                    ],
                )
                .map_err(PlayerStoreError::Storage)?;
        } else {
            self.connection
                .execute(
                    "DELETE FROM online_directory WHERE provider_id = ?1 AND room_id = ?2",
                    params![provider_id, room_id as i64],
                )
                .map_err(PlayerStoreError::Storage)?;
            if is_public != 0 {
                self.connection
                    .execute(
                        "UPDATE online_room_meta
                         SET is_public = 0, expires_at = 0, updated_at = ?3
                         WHERE room_id = ?1 AND provider_id = ?2",
                        params![room_id as i64, provider_id, now as i64],
                    )
                    .map_err(PlayerStoreError::Storage)?;
            }
        }
        Ok(())
    }

    pub fn online_room_summaries(
        &self,
        include_private: bool,
        mode: Option<u16>,
    ) -> Result<Vec<OnlineRoomSummary>, PlayerStoreError> {
        let now = now_seconds() as i64;
        self.connection
            .execute(
                "DELETE FROM online_directory WHERE expires_at <= ?1",
                params![now],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "UPDATE online_room_meta
                 SET is_public = 0, expires_at = 0, updated_at = ?1
                 WHERE is_public <> 0 AND expires_at > 0 AND expires_at <= ?1",
                params![now],
            )
            .map_err(PlayerStoreError::Storage)?;
        let mode = mode.map(i64::from);
        let mut summaries = Vec::new();
        if include_private {
            let mut statement = self
                .connection
                .prepare(
                    "SELECT m.room_id, c.match_type, c.scene_id, c.max_player_num,
                            (SELECT COUNT(*) FROM (
                                 SELECT player_id AS id FROM lobby_room_members r
                                 WHERE r.room_id = m.room_id
                                 UNION
                                 SELECT native_id AS id FROM online_room_sessions s
                                 WHERE s.room_id = m.room_id AND s.expires_at > ?1
                             )),
                            CASE WHEN m.is_public <> 0 AND m.expires_at > ?1 THEN 1 ELSE 0 END,
                            m.source
                     FROM online_room_meta m
                     JOIN lobby_custom_rooms c
                       ON c.room_id = m.room_id AND c.match_type <> 0
                     WHERE (?2 IS NULL OR c.match_type = ?2)
                     ORDER BY m.room_id",
                )
                .map_err(PlayerStoreError::Storage)?;
            let rows = statement
                .query_map(params![now, mode], |row| {
                    let room_id = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
                    let mode = u16::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(0);
                    let map_id = u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(0);
                    let capacity = row.get::<_, i64>(3)?.max(1) as usize;
                    let members = row.get::<_, i64>(4)?.max(0) as usize;
                    let public = row.get::<_, i64>(5)? != 0;
                    let source = row.get(6)?;
                    Ok(OnlineRoomSummary {
                        room_id,
                        mode,
                        map_id,
                        members,
                        capacity,
                        public,
                        source,
                    })
                })
                .map_err(PlayerStoreError::Storage)?;
            for row in rows {
                let summary = row.map_err(PlayerStoreError::Storage)?;
                if summary.room_id > 0 {
                    summaries.push(summary);
                }
            }
            return Ok(summaries);
        }
        let mut statement = self
            .connection
            .prepare(
                "SELECT room_id, mode, map_id, capacity, members, source
                 FROM online_directory
                 WHERE expires_at > ?1 AND (?2 IS NULL OR mode = ?2)
                 ORDER BY room_id",
            )
            .map_err(PlayerStoreError::Storage)?;
        let rows = statement
            .query_map(params![now, mode], |row| {
                let room_id = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
                let mode = u16::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(0);
                let map_id = u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(0);
                let capacity = row.get::<_, i64>(3)?.max(1) as usize;
                let members = row.get::<_, i64>(4)?.max(0) as usize;
                let source = row.get(5)?;
                Ok(OnlineRoomSummary {
                    room_id,
                    mode,
                    map_id,
                    members,
                    capacity,
                    public: true,
                    source,
                })
            })
            .map_err(PlayerStoreError::Storage)?;
        for row in rows {
            let summary = row.map_err(PlayerStoreError::Storage)?;
            if summary.room_id > 0 {
                summaries.push(summary);
            }
        }
        Ok(summaries)
    }

    /// Online rooms accept native game entry only after a verified admission.
    pub fn online_native_admission(
        &self,
        room_id: u64,
        player: PlayerId,
    ) -> Result<Option<bool>, PlayerStoreError> {
        let online: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM online_room_meta WHERE room_id=?1)",
            params![room_id as i64], |row| row.get(0),
        ).map_err(PlayerStoreError::Storage)?;
        if !online { return Ok(None); }
        let admitted = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM online_room_sessions s
             WHERE s.room_id=?1 AND s.native_id=?2 AND s.expires_at>?3
               AND ((s.actor_id=?2 AND s.source IN ('server','local'))
                 OR (s.source='guest' AND EXISTS(
                     SELECT 1 FROM online_guest_roles g
                     WHERE g.player_id=?2 AND g.session=s.session AND g.authenticated=1))))",
            params![room_id as i64, player.get(), now_seconds() as i64], |row| row.get(0),
        ).map_err(PlayerStoreError::Storage)?;
        Ok(Some(admitted))
    }

    /// Authenticate temporary guest credentials before normal player login.
    pub fn authenticate_online_guest(
        &self,
        player: PlayerId,
        credential: &[u8; 32],
    ) -> Result<crate::online_rooms::guest::GuestAuth, String> {
        crate::online_rooms::guest::authenticate(&self.connection, player.get(), credential)
    }

    /// Apply the authenticated guest's pending local blueprint snapshot once.
    /// `authenticate_online_guest` already does this atomically before login;
    /// this wrapper remains available for explicit verification or recovery.
    pub fn apply_online_guest_profile(
        &self,
        player: PlayerId,
    ) -> Result<crate::online_rooms::guest::GuestProfileApply, String> {
        crate::online_rooms::guest::profile::apply(&self.connection, player.get())
    }

    pub fn rooms(&self) -> Result<Vec<LobbyRoomStatus>, PlayerStoreError> {
        let mut counts = std::collections::BTreeMap::new();
        let mut statement = self
            .connection
            .prepare("SELECT room_id, COUNT(*) FROM lobby_room_members GROUP BY room_id")
            .map_err(PlayerStoreError::Storage)?;
        let rows = statement
            .query_map([], |row| {
                let room_id = row.get::<_, i64>(0)?;
                Ok((
                    u64::try_from(room_id).unwrap_or(u64::MAX),
                    row.get::<_, i64>(1)?.max(0) as usize,
                ))
            })
            .map_err(PlayerStoreError::Storage)?;
        for row in rows {
            let (room_id, players) = row.map_err(PlayerStoreError::Storage)?;
            counts.insert(room_id, players);
        }
        drop(statement);
        default_rooms()
            .into_iter()
            .map(|room| {
                let room = self.apply_capacity(room)?;
                let players = counts.get(&room.id).copied().unwrap_or(0);
                Ok(LobbyRoomStatus {
                    id: room.id,
                    name: room.name,
                    match_type: room.match_type,
                    mode_name: room.mode_name,
                    scene_id: room.scene_id,
                    players,
                    capacity: room.capacity,
                    load_limit: room.load_limit,
                    running: room.id == LOBBY_ROOM_ID || players > 0,
                })
            })
            .collect()
    }

    pub fn room(&self, id: u64) -> Result<Option<LobbyRoomStatus>, PlayerStoreError> {
        Ok(self.rooms()?.into_iter().find(|room| room.id == id))
    }

    pub fn join_pending(&self, player: PlayerId, room_id: u64) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "INSERT INTO lobby_pending_joins (player_id, room_id, created_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (player_id) DO UPDATE SET
                     room_id = excluded.room_id,
                     created_at = excluded.created_at",
                params![player.get(), room_id as i64, now_seconds() as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub fn pending_room(&self, player: PlayerId) -> Result<Option<u64>, PlayerStoreError> {
        self.connection
            .query_row(
                "SELECT room_id FROM lobby_pending_joins WHERE player_id = ?1",
                params![player.get()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?
            .map(|id| {
                u64::try_from(id).map_err(|_| {
                    PlayerStoreError::Storage(rusqlite::Error::IntegralValueOutOfRange(0, id))
                })
            })
            .transpose()
    }

    /// Consume the pending target exactly once. The game listener calls this
    /// immediately before selecting the room for a Game1200 request.
    pub fn take_pending_room(&self, player: PlayerId) -> Result<Option<u64>, PlayerStoreError> {
        let pending = self.pending_room(player)?;
        if pending.is_some() {
            self.connection
                .execute(
                    "DELETE FROM lobby_pending_joins WHERE player_id = ?1",
                    params![player.get()],
                )
                .map_err(PlayerStoreError::Storage)?;
        }
        Ok(pending)
    }

    pub fn enter_room(
        &self,
        player: PlayerId,
        ticket: &[u8; 32],
        room_id: u64,
    ) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "INSERT INTO lobby_room_members (player_id, room_id, ticket, joined_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (player_id) DO UPDATE SET
                     room_id = excluded.room_id,
                     ticket = excluded.ticket,
                     joined_at = excluded.joined_at",
                params![
                    player.get(),
                    room_id as i64,
                    ticket.as_slice(),
                    now_seconds() as i64
                ],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_ready WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_seats WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    /// Atomically admit a Game4831 waiting-room join without changing the
    /// automatic-match path, which may use several scenes for one mode.
    pub fn enter_waiting_room(
        &self,
        player: PlayerId,
        ticket: &[u8; 32],
        room_id: u64,
    ) -> Result<bool, PlayerStoreError> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.connection,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(PlayerStoreError::Storage)?;
        let Some(room) = self.configured_room(room_id)? else {
            return Ok(false);
        };
        let already_member: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM lobby_room_members WHERE player_id=?1 AND room_id=?2)",
                params![player.get(), room_id as i64],
                |row| row.get(0),
            )
            .map_err(PlayerStoreError::Storage)?;
        if !already_member && let Some(capacity) = room.capacity {
            let count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM lobby_room_members WHERE room_id=?1",
                    params![room_id as i64],
                    |row| row.get(0),
                )
                .map_err(PlayerStoreError::Storage)?;
            if count >= capacity as i64 {
                return Ok(false);
            }
        }
        self.enter_room(player, ticket, room_id)?;
        tx.commit().map_err(PlayerStoreError::Storage)?;
        Ok(true)
    }

    pub fn leave_room(&self, player: PlayerId) -> Result<(), PlayerStoreError> {
        let room_id = self.member_room(player)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_members WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_ready WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_seats WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_custom_rooms
                 WHERE owner_id <> 0
                   AND room_id NOT IN (SELECT room_id FROM lobby_room_members)
                   AND room_id NOT IN (SELECT room_id FROM lobby_room_watchers)
                   AND NOT EXISTS (SELECT 1 FROM online_room_sessions s
                                   WHERE s.room_id=lobby_custom_rooms.room_id AND s.expires_at>?1)",
                params![now_seconds() as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        if let Some(room_id) = room_id {
            self.connection
                .execute(
                    "UPDATE lobby_custom_rooms
                     SET owner_id = COALESCE(
                         (SELECT MIN(player_id) FROM lobby_room_members WHERE room_id = ?1),
                         owner_id)
                     WHERE room_id = ?1 AND owner_id = ?2",
                    params![room_id as i64, player.get()],
                )
                .map_err(PlayerStoreError::Storage)?;
        }
        Ok(())
    }

    pub fn members(&self, room_id: u64) -> Result<Vec<u64>, PlayerStoreError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT player_id FROM lobby_room_members WHERE room_id = ?1 ORDER BY player_id",
            )
            .map_err(PlayerStoreError::Storage)?;
        let rows = statement
            .query_map(params![room_id as i64], |row| row.get::<_, i64>(0))
            .map_err(PlayerStoreError::Storage)?;
        let mut members = Vec::new();
        for row in rows {
            let id = row.map_err(PlayerStoreError::Storage)?;
            if let Ok(id) = u64::try_from(id) {
                members.push(id);
            }
        }
        Ok(members)
    }

    /// Put one player in the room's native watch seat. The same player is
    /// removed from the playing-member table so room capacities and score
    /// rosters cannot count a spectator as a competitor.
    pub fn enter_watcher(&self, player: PlayerId, room_id: u64) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "INSERT INTO lobby_room_watchers (player_id, room_id, joined_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (player_id) DO UPDATE SET
                     room_id = excluded.room_id,
                     joined_at = excluded.joined_at",
                params![player.get(), room_id as i64, now_seconds() as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_members WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_ready WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_room_seats WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "UPDATE lobby_custom_rooms
                 SET owner_id = COALESCE(
                     (SELECT MIN(player_id) FROM lobby_room_members WHERE room_id = ?1),
                     owner_id)
                 WHERE room_id = ?1 AND owner_id = ?2",
                params![room_id as i64, player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub fn leave_watcher(&self, player: PlayerId) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "DELETE FROM lobby_room_watchers WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        self.connection
            .execute(
                "DELETE FROM lobby_custom_rooms
                 WHERE owner_id <> 0
                   AND room_id NOT IN (SELECT room_id FROM lobby_room_members)
                   AND room_id NOT IN (SELECT room_id FROM lobby_room_watchers)
                   AND NOT EXISTS (SELECT 1 FROM online_room_sessions s
                                   WHERE s.room_id=lobby_custom_rooms.room_id AND s.expires_at>?1)",
                params![now_seconds() as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub fn watchers(&self, room_id: u64) -> Result<Vec<u64>, PlayerStoreError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT player_id FROM lobby_room_watchers
                 WHERE room_id = ?1 ORDER BY player_id",
            )
            .map_err(PlayerStoreError::Storage)?;
        let rows = statement
            .query_map(params![room_id as i64], |row| row.get::<_, i64>(0))
            .map_err(PlayerStoreError::Storage)?;
        let mut watchers = Vec::new();
        for row in rows {
            let id = row.map_err(PlayerStoreError::Storage)?;
            if let Ok(id) = u64::try_from(id) {
                watchers.push(id);
            }
        }
        Ok(watchers)
    }

    pub fn watcher_room(&self, player: PlayerId) -> Result<Option<u64>, PlayerStoreError> {
        self.connection
            .query_row(
                "SELECT room_id FROM lobby_room_watchers WHERE player_id = ?1",
                params![player.get()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?
            .map(|id| {
                u64::try_from(id).map_err(|_| {
                    PlayerStoreError::Storage(rusqlite::Error::IntegralValueOutOfRange(0, id))
                })
            })
            .transpose()
    }

    pub fn member_room(&self, player: PlayerId) -> Result<Option<u64>, PlayerStoreError> {
        self.connection
            .query_row(
                "SELECT room_id FROM lobby_room_members WHERE player_id = ?1",
                params![player.get()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?
            .map(|id| {
                u64::try_from(id).map_err(|_| {
                    PlayerStoreError::Storage(rusqlite::Error::IntegralValueOutOfRange(0, id))
                })
            })
            .transpose()
    }

    /// Allocate and store one native custom room. Custom rooms live in their
    /// own id range so they never alias the static lobby list (notably 600).
    pub fn create_custom_room(
        &self,
        owner: PlayerId,
        match_type: u16,
        max_player_num: u8,
        scene_id: u64,
        room_settings: &[(String, String)],
        ban_type_ids: &[u32],
    ) -> Result<LobbyRoom, PlayerStoreError> {
        let room_id = self
            .connection
            .query_row(
                "SELECT COALESCE(MAX(room_id), 100000) + 1 FROM lobby_custom_rooms",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(PlayerStoreError::Storage)?
            .max(100001) as u64;
        let mut room_settings = normalize_room_settings(match_type, room_settings);
        // The owner sets the password separately. Public room options cannot
        // supply a stored verifier or claim that a new room is already locked.
        room_settings.retain(|(key, _)| key != "password_required");
        let settings = serde_json::to_string(&room_settings)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        let bans = serde_json::to_string(ban_type_ids)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        self.connection
            .execute(
                "INSERT INTO lobby_custom_rooms
                 (room_id, owner_id, match_type, scene_id, max_player_num,
                  room_settings, ban_type_ids, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    room_id as i64,
                    owner.get(),
                    i64::from(match_type),
                    scene_id as i64,
                    i64::from(max_player_num),
                    settings,
                    bans,
                    now_seconds() as i64
                ],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(LobbyRoom {
            id: room_id,
            name: "自定义房间",
            mode_name: custom_mode_name(match_type),
            match_type,
            scene_id,
            capacity: Some(usize::from(max_player_num)),
            load_limit: LOAD_LIMIT,
            created_at: now_seconds(),
        })
    }

    pub fn custom_room(&self, room_id: u64) -> Result<Option<LobbyRoom>, PlayerStoreError> {
        self.connection
            .query_row(
                "SELECT match_type, scene_id, max_player_num, created_at
                 FROM lobby_custom_rooms WHERE room_id = ?1 AND match_type <> 0",
                params![room_id as i64],
                |row| {
                    Ok(LobbyRoom {
                        id: room_id,
                        name: "自定义房间",
                        mode_name: custom_mode_name(row.get::<_, i64>(0)? as u16),
                        match_type: row.get::<_, i64>(0)? as u16,
                        scene_id: row.get::<_, i64>(1)? as u64,
                        capacity: Some(row.get::<_, i64>(2)?.max(1) as usize),
                        load_limit: LOAD_LIMIT,
                        created_at: row.get::<_, i64>(3)? as u64,
                    })
                },
            )
            .optional()
            .map_err(PlayerStoreError::Storage)
    }

    pub fn set_room_password(
        &self,
        room_id: u64,
        owner: PlayerId,
        password: Option<&str>,
    ) -> Result<bool, PlayerStoreError> {
        let stored: Option<(i64, String)> = self
            .connection
            .query_row(
                "SELECT owner_id, room_settings FROM lobby_custom_rooms
                 WHERE room_id = ?1 AND match_type <> 0",
                params![room_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        let Some((owner_id, settings)) = stored else {
            return Ok(false);
        };
        if owner_id != owner.get() {
            return Ok(false);
        }
        let mut settings = serde_json::from_str::<Vec<(String, String)>>(&settings)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        settings.retain(|(key, _)| !key.starts_with("password_"));
        if let Some(password) = password.filter(|value| !value.is_empty()) {
            let mut salt = [0u8; 16];
            getrandom::fill(&mut salt).map_err(|_| PlayerStoreError::Random)?;
            let salt =
                SaltString::encode_b64(&salt).map_err(|_| PlayerStoreError::PasswordHash)?;
            let hash = Argon2::default()
                .hash_password(password.as_bytes(), &salt)
                .map(|hash| hash.to_string())
                .map_err(|_| PlayerStoreError::PasswordHash)?;
            settings.push(("password_hash".to_owned(), hash));
        }
        let settings = serde_json::to_string(&settings)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        let updated = self.connection
            .execute(
                "UPDATE lobby_custom_rooms SET room_settings = ?2 WHERE room_id = ?1 AND owner_id = ?3",
                params![room_id as i64, settings, owner.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(updated == 1)
    }

    fn room_password_hash(
        &self,
        room_id: u64,
    ) -> Result<Option<String>, PlayerStoreError> {
        let settings: Option<String> = self
            .connection
            .query_row(
                "SELECT room_settings FROM lobby_custom_rooms WHERE room_id = ?1",
                params![room_id as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        let Some(settings) = settings else {
            return Ok(None);
        };
        let entries = serde_json::from_str::<Vec<(String, String)>>(&settings)
            .map_err(|_| PlayerStoreError::Storage(rusqlite::Error::InvalidQuery))?;
        Ok(entries.into_iter().find_map(|(key, value)| {
            (key == "password_hash").then_some(value)
        }))
    }

    pub fn room_password_required(&self, room_id: u64) -> Result<bool, PlayerStoreError> {
        self.room_password_hash(room_id).map(|hash| hash.is_some())
    }

    pub fn verify_room_password(
        &self,
        room_id: u64,
        password: &str,
    ) -> Result<bool, PlayerStoreError> {
        let Some(stored) = self.room_password_hash(room_id)? else {
            return Ok(false);
        };
        let parsed = PasswordHash::new(&stored).map_err(|_| PlayerStoreError::PasswordHash)?;
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok())
    }

    pub fn room_lookup(&self, room_id: u64) -> Result<Option<LobbyRoom>, PlayerStoreError> {
        Ok(find_room(room_id).or(self.custom_room(room_id)?))
    }

    fn apply_capacity(&self, mut room: LobbyRoom) -> Result<LobbyRoom, PlayerStoreError> {
        let original = room.capacity.unwrap_or_else(|| {
            if crate::arena_infinite::is_infinite_arena(room.match_type) {
                crate::world::arena_room_capacity(room.match_type).unwrap_or(usize::MAX)
            } else {
                usize::MAX
            }
        });
        let configured =
            crate::room_capacity::effective_capacity(&self.connection, room.match_type, original)
                .map_err(PlayerStoreError::Storage)?;
        // Custom rooms remain bounded by the room owner's selected capacity.
        let capacity = if find_room(room.id).is_none() {
            configured.min(original)
        } else {
            configured
        };
        room.capacity = (capacity != usize::MAX).then_some(capacity);
        Ok(room)
    }

    /// Resolve a public or custom room with the current configured limit.
    pub fn configured_room(&self, room_id: u64) -> Result<Option<LobbyRoom>, PlayerStoreError> {
        self.room_lookup(room_id)?
            .map(|room| self.apply_capacity(room))
            .transpose()
    }

    /// Resolve the public entry for a mode with the same capacity policy.
    pub fn configured_room_for_match_type(
        &self,
        match_type: u16,
    ) -> Result<Option<LobbyRoom>, PlayerStoreError> {
        room_for_match_type(match_type)
            .map(|room| self.apply_capacity(room))
            .transpose()
    }

    pub fn set_ready(&self, player: PlayerId, ready: bool) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "INSERT INTO lobby_room_ready (player_id, ready) VALUES (?1, ?2)
                 ON CONFLICT (player_id) DO UPDATE SET ready = excluded.ready",
                params![player.get(), if ready { 1_i64 } else { 0_i64 }],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub fn is_ready(&self, player: PlayerId) -> Result<bool, PlayerStoreError> {
        self.connection
            .query_row(
                "SELECT ready FROM lobby_room_ready WHERE player_id = ?1",
                params![player.get()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map(|value| value.is_some_and(|ready| ready != 0))
            .map_err(PlayerStoreError::Storage)
    }

    pub fn set_seat(&self, player: PlayerId, seat: u64) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "INSERT INTO lobby_room_seats (player_id, seat) VALUES (?1, ?2)
                 ON CONFLICT (player_id) DO UPDATE SET seat = excluded.seat",
                params![player.get(), seat as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    fn ordered_members(&self, room_id: u64) -> Result<Vec<u64>, PlayerStoreError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT m.player_id FROM lobby_room_members m
                 LEFT JOIN lobby_room_seats s ON s.player_id = m.player_id
                 WHERE m.room_id = ?1
                 ORDER BY COALESCE(s.seat, 1000000), m.player_id",
            )
            .map_err(PlayerStoreError::Storage)?;
        let rows = statement
            .query_map(params![room_id as i64], |row| row.get::<_, i64>(0))
            .map_err(PlayerStoreError::Storage)?;
        let mut members = Vec::new();
        for row in rows {
            let id = row.map_err(PlayerStoreError::Storage)?;
            if let Ok(id) = u64::try_from(id) {
                members.push(id);
            }
        }
        Ok(members)
    }

    pub fn snapshot(&self, room_id: u64) -> Result<Option<LobbyRoomSnapshot>, PlayerStoreError> {
        let Some(room) = self.configured_room(room_id)? else {
            return Ok(None);
        };
        let members = self.ordered_members(room_id)?;
        let watchers = self.watchers(room_id)?;
        let stored_owner = self
            .connection
            .query_row(
                "SELECT owner_id FROM lobby_custom_rooms WHERE room_id = ?1",
                params![room_id as i64],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?;
        let owner = stored_owner
            .and_then(|id| u64::try_from(id).ok())
            .filter(|id| *id != 0)
            .or_else(|| members.first().copied())
            .unwrap_or(0);
        let (room_settings, ban_type_ids) = self
            .connection
            .query_row(
                "SELECT room_settings, ban_type_ids FROM lobby_custom_rooms WHERE room_id = ?1",
                params![room_id as i64],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(PlayerStoreError::Storage)?
            .map(|(settings, bans)| {
                (
                    serde_json::from_str::<Vec<(String, String)>>(&settings).unwrap_or_default(),
                    serde_json::from_str::<Vec<u32>>(&bans).unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        let room_settings = normalize_room_settings(room.match_type, &room_settings);
        Ok(Some(LobbyRoomSnapshot {
            room,
            owner,
            members,
            watchers,
            room_settings,
            ban_type_ids,
        }))
    }

    pub fn mark_online(&self, player: PlayerId) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "INSERT INTO lobby_online_players (player_id, last_seen)
                 VALUES (?1, ?2)
                 ON CONFLICT (player_id) DO UPDATE SET last_seen = excluded.last_seen",
                params![player.get(), now_seconds() as i64],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub fn mark_offline(&self, player: PlayerId) -> Result<(), PlayerStoreError> {
        self.connection
            .execute(
                "DELETE FROM lobby_online_players WHERE player_id = ?1",
                params![player.get()],
            )
            .map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub fn is_online(&self, player: PlayerId) -> Result<bool, PlayerStoreError> {
        self.connection
            .query_row(
                "SELECT 1 FROM lobby_online_players WHERE player_id = ?1",
                params![player.get()],
                |_| Ok(()),
            )
            .optional()
            .map(|value| value.is_some())
            .map_err(PlayerStoreError::Storage)
    }

    /// Remove memberships and online marks left by a previous server process.
    pub fn reset_runtime_state(&self) -> Result<(), PlayerStoreError> {
        if let Err(error) = crate::online_rooms::guest::cleanup_on_restart(&self.connection) {
            eprintln!("temporary guest startup cleanup failed: {error}");
        }
        self.connection
            .execute_batch(
                "DELETE FROM lobby_room_members;
                 DELETE FROM lobby_room_watchers;
                 DELETE FROM lobby_custom_rooms;
                 DELETE FROM lobby_room_ready;
                 DELETE FROM lobby_room_seats;
                 DELETE FROM lobby_online_players;
                 DELETE FROM online_room_sessions;
                 DELETE FROM online_room_capabilities;
                 DELETE FROM online_room_meta;
                 DELETE FROM online_directory;
                 DELETE FROM online_guest_profiles
                  WHERE session NOT IN (SELECT session FROM online_guest_roles);",
            )
            .map_err(PlayerStoreError::Storage)
    }
}


