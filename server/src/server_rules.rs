//! One set of persisted rules for the console, login and game commands.
use crate::admin_store::StoreError;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

#[derive(serde::Deserialize, Debug)]
#[serde(default)]
pub(crate) struct Rules {
    pub server_name: String,
    pub startup_mode: String,
    pub motd: String,
    pub maintenance_mode: bool,
    pub maintenance_message: String,
    pub max_players: usize,
    pub account_login: bool,
    pub paired_login: bool,
    pub guest_login: bool,
    pub whitelist_enabled: bool,
    pub whitelist: Vec<i64>,
    pub pvp: bool,
    pub creative_duel_only: bool,
    pub whispers: bool,
    pub item_commands: bool,
    pub create_rooms: bool,
    pub public_rooms: bool,
    pub whisper_max_chars: usize,
    pub report_min_chars: usize,
    pub spawn_kits: bool,
    pub claim_kits: bool,
    pub change_hp: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            server_name: "Multiple Universe".into(),
            startup_mode: "inherit".into(),
            motd: String::new(),
            maintenance_mode: false,
            maintenance_message: "服务器维护中，请稍后再试".into(),
            max_players: 0,
            account_login: true,
            paired_login: true,
            guest_login: true,
            whitelist_enabled: false,
            whitelist: vec![],
            pvp: true,
            creative_duel_only: false,
            whispers: true,
            item_commands: true,
            create_rooms: true,
            public_rooms: true,
            whisper_max_chars: 60,
            report_min_chars: 1,
            spawn_kits: true,
            claim_kits: true,
            change_hp: true,
        }
    }
}

impl Rules {
    pub fn defaults() -> Value {
        let r = Self::default();
        json!({
            "general": {"server_name":r.server_name,"motd":r.motd,"maintenance_mode":r.maintenance_mode,
                "maintenance_message":r.maintenance_message,"max_players":r.max_players},
            "login": {"account_login":r.account_login,"paired_login":r.paired_login,"guest_login":r.guest_login,
                "whitelist_enabled":r.whitelist_enabled,"whitelist":r.whitelist,
                "allow_register":true,"invite_code_required":false,"verification_required":false},
            "game": {"startup_mode":r.startup_mode,"pvp":r.pvp,"creative_duel_only":r.creative_duel_only,
                "whispers":r.whispers,"item_commands":r.item_commands,
                "create_rooms":r.create_rooms,"public_rooms":r.public_rooms},
            "moderation": {"whisper_max_chars":r.whisper_max_chars,"report_min_chars":r.report_min_chars},
            "features": {"spawn_kits":r.spawn_kits,"claim_kits":r.claim_kits,"change_hp":r.change_hp}
        })
    }

    pub fn read(db: &Connection) -> rusqlite::Result<Self> {
        // The admin process may create this table after the game connection
        // opens. A SQL read observes schema changes made by other connections.
        let configured: bool = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                           WHERE type='table' AND name='admin_settings')",
        )?.query_row([], |row| row.get(0))?;
        if !configured {
            return Ok(Self::default());
        }
        let mut stmt = db.prepare_cached(
            "SELECT category,setting_key,setting_value FROM admin_settings
             WHERE category IN ('general','login','game','moderation','features')",
        )?;
        let mut rows = stmt.query([])?;
        let defaults = Self::defaults();
        let mut fields = Map::new();
        while let Some(row) = rows.next()? {
            let category: String = row.get(0)?;
            let key: String = row.get(1)?;
            let expected = &defaults[&category][&key];
            if expected.is_null() {
                continue;
            }
            let value: Value = serde_json::from_str(&row.get::<_, String>(2)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            // Older consoles wrote booleans as numbers or text.
            fields.insert(
                key,
                if expected.is_boolean() {
                    json!(crate::penalty_gate::flag(&value))
                } else {
                    value
                },
            );
        }
        serde_json::from_value(Value::Object(fields)).map_err(|_| rusqlite::Error::InvalidQuery)
    }

    pub fn validate(category: &str, values: &Map<String, Value>) -> Result<(), StoreError> {
        let defaults = Self::defaults();
        for (key, value) in values {
            let expected = &defaults[category][key];
            let valid = match (category, key.as_str()) {
                ("game", "startup_mode") => matches!(value.as_str(), Some("inherit" | "main" | "both" | "lobby")),
                ("general", "max_players") => value.as_u64().is_some_and(|n| n <= 256),
                ("general", "server_name" | "motd" | "maintenance_message") => {
                    value.as_str().is_some_and(|text| {
                        (key == "motd" || !text.trim().is_empty())
                            && !text.chars().any(char::is_control)
                            && text.chars().count() <= if key == "server_name" { 48 } else { 160 }
                    })
                }
                ("login", "whitelist") => value
                    .as_array()
                    .is_some_and(|ids| ids.iter().all(|id| id.as_i64().is_some_and(|n| n > 0))),
                ("moderation", "whisper_max_chars" | "report_min_chars") => {
                    value.as_u64().is_some_and(|n| (1..=60).contains(&n))
                }
                ("game", _) if expected.is_null() => false,
                _ if expected.is_boolean() => value.is_boolean(),
                _ => true, // Preserve extension settings owned by other modules.
            };
            if !valid {
                return Err(StoreError::Invalid("server rule"));
            }
        }
        Ok(())
    }
}


