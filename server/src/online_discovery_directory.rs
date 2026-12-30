//! Expiring room summaries for the optional central directory.

use std::path::Path;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const DEFAULT_LEASE_SECONDS: u64 = 90;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Summary {
    pub provider_id: String,
    pub room_id: String,
    pub mode: Value,
    pub map: Value,
    pub players: u64,
    pub capacity: Option<u64>,
    pub join: String,
    pub host: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_port: Option<u16>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub required_capabilities: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_tls_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_tls_port: Option<u16>,
}

impl Summary {
    pub(super) fn parse(value: Value) -> Result<Self, String> {
        let summary: Self = serde_json::from_value(value)
            .map_err(|error| format!("无效的房间摘要: {error}"))?;
        let short = |text: &str| !text.is_empty() && text.len() <= 255;
        let scalar = |value: &Value| {
            value.as_str().is_some_and(short) || value.as_u64().is_some()
        };
        if !short(&summary.provider_id)
            || !short(&summary.room_id)
            || !scalar(&summary.mode)
            || !scalar(&summary.map)
            || !short(&summary.join)
            || !short(&summary.host)
            || summary.port == 0
            || summary.tls_port == Some(0)
            || summary.required_capabilities.iter().any(|(name, version)| !short(name) || *version == 0)
            || !valid_pair(&summary.tunnel_host, summary.tunnel_port)
            || !valid_tls_port(&summary.tunnel_host, summary.tunnel_tls_port)
            || !valid_pair(&summary.relay_host, summary.relay_port)
            || !valid_tls_port(&summary.relay_host, summary.relay_tls_port)
        {
            return Err("房间摘要字段不完整或无效".to_owned());
        }
        Ok(summary)
    }
}

fn valid_pair(host: &Option<String>, port: Option<u16>) -> bool {
    match (host, port) {
        (None, None) => true,
        (Some(host), Some(port)) => !host.is_empty() && host.len() <= 255 && port != 0,
        _ => false,
    }
}

fn valid_tls_port(host: &Option<String>, port: Option<u16>) -> bool {
    match (host, port) {
        (_, None) => true,
        (Some(_), Some(port)) => port != 0,
        (None, Some(_)) => false,
    }
}

fn database(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open(path).map_err(|error| error.to_string())?;
    connection
        .busy_timeout(std::time::Duration::from_secs(3))
        .map_err(|error| error.to_string())?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS online_directory_rooms (
             provider_id TEXT NOT NULL,
             room_id TEXT NOT NULL,
             summary TEXT NOT NULL,
             lease_token TEXT NOT NULL,
             expires_at INTEGER NOT NULL,
             PRIMARY KEY (provider_id, room_id)
         );",
    ).map_err(|error| error.to_string())?;
    Ok(connection)
}

fn timestamp() -> Result<i64, String> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    i64::try_from(elapsed.as_secs()).map_err(|error| error.to_string())
}

fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn register(request: &Value, path: &Path) -> Result<Value, String> {
    let object = request.as_object().ok_or("目录请求必须是 JSON 对象")?;
    if object.keys().any(|key| !matches!(key.as_str(), "op" | "summary" | "lease_token" | "ttl_seconds")) {
        return Err("目录登记只接受房间摘要和续期字段".to_owned());
    }
    let summary = Summary::parse(request.get("summary").cloned().unwrap_or(Value::Null))?;
    let requested_token = request.get("lease_token").and_then(Value::as_str);
    let ttl = request
        .get("ttl_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LEASE_SECONDS)
        .clamp(15, 300);
    let now = timestamp()?;
    let expires_at = now + ttl as i64;
    let mut connection = database(path)?;
    let transaction = connection.transaction().map_err(|error| error.to_string())?;
    transaction.execute("DELETE FROM online_directory_rooms WHERE expires_at <= ?1", [now])
        .map_err(|error| error.to_string())?;
    let current: Option<String> = transaction.query_row(
        "SELECT lease_token FROM online_directory_rooms WHERE provider_id = ?1 AND room_id = ?2",
        params![summary.provider_id, summary.room_id],
        |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    let token = match current {
        Some(token) if requested_token == Some(token.as_str()) => token,
        Some(_) => return Err("房间目录登记凭据不匹配".to_owned()),
        None => new_token()?,
    };
    let encoded = serde_json::to_string(&summary).map_err(|error| error.to_string())?;
    transaction.execute(
        "INSERT INTO online_directory_rooms (provider_id, room_id, summary, lease_token, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(provider_id, room_id) DO UPDATE SET summary = excluded.summary,
             lease_token = excluded.lease_token, expires_at = excluded.expires_at",
        params![summary.provider_id, summary.room_id, encoded, token, expires_at],
    ).map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(json!({"ok": true, "lease_token": token, "expires_at": expires_at, "ttl_seconds": ttl}))
}

fn remove(request: &Value, path: &Path) -> Result<Value, String> {
    let field = |name: &str| request.get(name).and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("缺少 {name}"));
    let provider_id = field("provider_id")?;
    let room_id = field("room_id")?;
    let token = field("lease_token")?;
    let connection = database(path)?;
    let count = connection.execute(
        "DELETE FROM online_directory_rooms WHERE provider_id = ?1 AND room_id = ?2 AND lease_token = ?3",
        params![provider_id, room_id, token],
    ).map_err(|error| error.to_string())?;
    if count == 0 {
        let exists: Option<i64> = connection.query_row(
            "SELECT 1 FROM online_directory_rooms WHERE provider_id=?1 AND room_id=?2 AND expires_at>?3",
            params![provider_id, room_id, timestamp()?], |row| row.get(0),
        ).optional().map_err(|error| error.to_string())?;
        if exists.is_some() {
            return Err("房间目录登记凭据不匹配".to_owned());
        }
    }
    Ok(json!({"ok": true, "removed": count != 0}))
}

fn list(path: &Path) -> Result<Value, String> {
    let connection = database(path)?;
    let now = timestamp()?;
    connection.execute("DELETE FROM online_directory_rooms WHERE expires_at <= ?1", [now])
        .map_err(|error| error.to_string())?;
    let mut statement = connection.prepare(
        "SELECT summary, expires_at FROM online_directory_rooms ORDER BY provider_id, room_id",
    ).map_err(|error| error.to_string())?;
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|error| error.to_string())?;
    let mut rooms = Vec::new();
    for row in rows {
        let (encoded, expires_at) = row.map_err(|error| error.to_string())?;
        let mut room: Value = serde_json::from_str(&encoded).map_err(|error| error.to_string())?;
        room["expires_at"] = json!(expires_at);
        rooms.push(room);
    }
    Ok(json!({"ok": true, "rooms": rooms}))
}

pub(super) fn handle(request: &Value, path: &Path) -> Option<Value> {
    let result = match request.get("op").and_then(Value::as_str)? {
        "directory_register" => register(request, path),
        "directory_remove" => remove(request, path),
        "directory_list" => list(path),
        _ => return None,
    };
    Some(result.unwrap_or_else(|error| json!({"ok": false, "error": error})))
}
