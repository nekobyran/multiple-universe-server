//! Provider-side directory publication and automatic lease renewal.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{directory::Summary, transport};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    directory_url: String,
    provider_id: String,
    host: String,
    port: u16,
    #[serde(default)]
    tunnel_host: Option<String>,
    #[serde(default)]
    tunnel_port: Option<u16>,
    #[serde(default)]
    tunnel_tls_port: Option<u16>,
    #[serde(default)]
    relay_host: Option<String>,
    #[serde(default)]
    relay_port: Option<u16>,
    #[serde(default)]
    relay_tls_port: Option<u16>,
}

#[derive(Clone)]
struct Worker {
    signal: mpsc::SyncSender<()>,
    lock: Arc<Mutex<()>>,
    room_lock: Arc<Mutex<()>>,
    status: Arc<Mutex<Value>>,
}

static WORKERS: OnceLock<Mutex<HashMap<PathBuf, Worker>>> = OnceLock::new();

fn database(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open(path).map_err(|error| error.to_string())?;
    connection.busy_timeout(Duration::from_secs(3)).map_err(|error| error.to_string())?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS online_directory_config (
             id INTEGER PRIMARY KEY CHECK(id = 1), config TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS online_directory_leases (
             directory_url TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             room_id TEXT NOT NULL,
             lease_token TEXT NOT NULL,
             PRIMARY KEY(directory_url, provider_id, room_id)
         );",
    ).map_err(|error| error.to_string())?;
    Ok(connection)
}

fn get_config(connection: &Connection) -> Result<Option<Config>, String> {
    let config: Option<String> = connection.query_row(
        "SELECT config FROM online_directory_config WHERE id = 1", [], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    match config {
        Some(config) => serde_json::from_str(&config).map_err(|error| error.to_string()),
        None => Ok(None),
    }
}

pub(super) fn configure(request: &Value, path: &Path) -> Result<Value, String> {
    let value = request.get("config").ok_or("缺少 config，停用目录时设为 null")?;
    let config: Option<Config> = serde_json::from_value(value.clone())
        .map_err(|error| format!("无效的目录设置: {error}"))?;
    if let Some(config) = &config {
        if !transport::valid_url(&config.directory_url) {
            return Err("目录地址必须是 HTTP 或 HTTPS 的 /online 地址".to_owned());
        }
        let sample = json!({
            "provider_id": config.provider_id, "room_id": "validate", "mode": 0, "map": 0,
            "players": 0, "capacity": null, "join": "provider", "host": config.host,
            "port": config.port, "tunnel_host": config.tunnel_host, "tunnel_port": config.tunnel_port,
            "tunnel_tls_port": config.tunnel_tls_port,
            "relay_host": config.relay_host, "relay_port": config.relay_port,
            "relay_tls_port": config.relay_tls_port,
        });
        Summary::parse(sample)?;
    }
    let connection = database(path)?;
    if let Some(config) = &config {
        let encoded = serde_json::to_string(config).map_err(|error| error.to_string())?;
        connection.execute(
            "INSERT INTO online_directory_config(id, config) VALUES(1, ?1)
             ON CONFLICT(id) DO UPDATE SET config=excluded.config", [encoded],
        ).map_err(|error| error.to_string())?;
    } else {
        connection.execute("DELETE FROM online_directory_config WHERE id=1", [])
            .map_err(|error| error.to_string())?;
    }
    schedule(path)?;
    Ok(json!({"ok": true, "configured": config.is_some()}))
}

pub(super) fn settings(path: &Path) -> Result<Value, String> {
    let connection = database(path)?;
    Ok(json!({"ok": true, "config": get_config(&connection)?}))
}

fn room_id(room: &Value) -> Result<String, String> {
    let value = room.get("room_id").ok_or("房间列表缺少 room_id")?;
    match value {
        Value::String(value) if !value.is_empty() => Ok(value.clone()),
        Value::Number(number) if number.as_u64().is_some() => Ok(number.to_string()),
        _ => Err("房间列表的 room_id 无效".to_owned()),
    }
}

fn summary(
    room: &Value,
    config: &Config,
    connection: &Connection,
    tls_port: Option<u16>,
) -> Result<Summary, String> {
    let members = room.get("members").or_else(|| room.get("players"))
        .ok_or("房间列表缺少 members")?;
    let mut players = members.as_u64().or_else(|| members.as_array().map(|items| items.len() as u64))
        .ok_or("房间列表的 members 无效")?;
    let room_id = room_id(room)?;
    let sessions_exist: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='online_room_sessions')",
        [], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if sessions_exist {
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM (
                 SELECT player_id AS id FROM lobby_room_members WHERE room_id=?1
                 UNION SELECT native_id AS id FROM online_room_sessions WHERE room_id=?1 AND expires_at>unixepoch()
             )", [&room_id], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        players = u64::try_from(count).map_err(|error| error.to_string())?;
    }
    let value = json!({
        "provider_id": config.provider_id,
        "room_id": room_id,
        "mode": room.get("mode").cloned().unwrap_or(Value::Null),
        "map": room.get("map_id").or_else(|| room.get("map")).cloned().unwrap_or(Value::Null),
        "players": players,
        "capacity": room.get("capacity").cloned().unwrap_or(Value::Null),
        "join": room.get("join").and_then(Value::as_str).unwrap_or("provider"),
        "host": config.host,
        "port": config.port,
        "tls_port": tls_port,
        "required_capabilities": room.get("required_capabilities").cloned().unwrap_or_else(|| json!({})),
        "tunnel_host": config.tunnel_host,
        "tunnel_port": config.tunnel_port,
        "tunnel_tls_port": config.tunnel_tls_port,
        "relay_host": config.relay_host,
        "relay_port": config.relay_port,
        "relay_tls_port": config.relay_tls_port,
    });
    Summary::parse(value)
}

fn synchronize(path: &Path, room_lock: &Mutex<()>) -> Result<Value, String> {
    let connection = database(path)?;
    let config = get_config(&connection)?;
    // Room listing renews only rooms with a live session, even when no central
    // directory is configured. The provider owns that lifecycle.
    let listing = {
        let _guard = room_lock.lock().map_err(|_| "房间服务状态不可用".to_owned())?;
        crate::online_rooms::handle(json!({"op":"list"}), path)
    };
    if listing.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(listing.get("error").and_then(Value::as_str).unwrap_or("读取房间失败").to_owned());
    }
    let rooms = listing.get("rooms").and_then(Value::as_array).ok_or("房间列表格式无效")?;
    let mut summaries = Vec::new();
    if let Some(config) = &config {
        let tls_port = super::bridge::provider_info(path).map(|info| info.port);
        for room in rooms {
            if room.get("public").and_then(Value::as_bool) == Some(false) { continue; }
            summaries.push(summary(room, config, &connection, tls_port)?);
        }
    }
    let wanted: HashSet<String> = summaries.iter().map(|summary| summary.room_id.clone()).collect();
    let mut statement = connection.prepare(
        "SELECT directory_url, provider_id, room_id, lease_token FROM online_directory_leases",
    ).map_err(|error| error.to_string())?;
    let rows = statement.query_map([], |row| Ok((
        row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?,
    ))).map_err(|error| error.to_string())?;
    let leases = rows.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    drop(statement);
    let mut errors = Vec::new();
    let mut unavailable = HashSet::new();
    for (url, provider, room, token) in leases {
        let current = config.as_ref().is_some_and(|config| {
            config.directory_url == url && config.provider_id == provider && wanted.contains(&room)
        });
        if current { continue; }
        if unavailable.contains(&url) { continue; }
        let response = transport::post_json(&url, &json!({
            "op":"directory_remove", "provider_id":provider, "room_id":room, "lease_token":token,
        }));
        match response {
            Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                connection.execute(
                    "DELETE FROM online_directory_leases WHERE directory_url=?1 AND provider_id=?2 AND room_id=?3",
                    params![url, provider, room],
                ).map_err(|error| error.to_string())?;
            }
            Ok(value) => errors.push(value.get("error").and_then(Value::as_str).unwrap_or("撤回登记失败").to_owned()),
            Err(error) => {
                unavailable.insert(url);
                errors.push(error);
            }
        }
    }
    let mut statuses = serde_json::Map::new();
    let mut connection_error = config.as_ref().and_then(|config| {
        unavailable.contains(&config.directory_url).then(|| "无法连接中央目录".to_owned())
    });
    if let Some(config) = &config {
        for summary in summaries {
            if let Some(error) = &connection_error {
                statuses.insert(summary.room_id, json!({"published":false,"error":error}));
                continue;
            }
            let token: Option<String> = connection.query_row(
                "SELECT lease_token FROM online_directory_leases WHERE directory_url=?1 AND provider_id=?2 AND room_id=?3",
                params![config.directory_url, config.provider_id, summary.room_id], |row| row.get(0),
            ).optional().map_err(|error| error.to_string())?;
            let response = transport::post_json(&config.directory_url, &json!({
                "op":"directory_register", "summary":summary, "lease_token":token, "ttl_seconds":90,
            }));
            match response {
                Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let token = value.get("lease_token").and_then(Value::as_str).ok_or("目录未返回续期凭据")?;
                    connection.execute(
                        "INSERT INTO online_directory_leases(directory_url,provider_id,room_id,lease_token)
                         VALUES(?1,?2,?3,?4) ON CONFLICT(directory_url,provider_id,room_id)
                         DO UPDATE SET lease_token=excluded.lease_token",
                        params![config.directory_url, config.provider_id, summary.room_id, token],
                    ).map_err(|error| error.to_string())?;
                    statuses.insert(summary.room_id, json!({"published":true,"expires_at":value["expires_at"]}));
                }
                Ok(value) => {
                    let error = value.get("error").and_then(Value::as_str).unwrap_or("目录登记失败");
                    statuses.insert(summary.room_id, json!({"published":false,"error":error}));
                }
                Err(error) => {
                    statuses.insert(summary.room_id, json!({"published":false,"error":error}));
                    connection_error = Some(error);
                }
            }
        }
    }
    Ok(json!({"ok":errors.is_empty(), "configured":config.is_some(), "rooms":statuses, "errors":errors}))
}

fn worker(path: &Path) -> Result<Worker, String> {
    let mut workers = WORKERS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "目录续期状态不可用".to_owned())?;
    if let Some(worker) = workers.get(path) { return Ok(worker.clone()); }
    let (sender, receiver) = mpsc::sync_channel(1);
    let lock = Arc::new(Mutex::new(()));
    let room_lock = Arc::new(Mutex::new(()));
    let status = Arc::new(Mutex::new(json!({"ok":false, "error":"目录尚未同步"})));
    let thread_lock = lock.clone();
    let thread_room_lock = room_lock.clone();
    let thread_status = status.clone();
    let thread_path = path.to_path_buf();
    std::thread::Builder::new().name("online-directory-renewal".into()).spawn(move || loop {
        match receiver.recv_timeout(Duration::from_secs(20)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {
                match thread_lock.lock() {
                    Ok(_guard) => {
                        let result = match synchronize(&thread_path, &thread_room_lock) {
                            Ok(value) => value,
                            Err(error) => {
                                eprintln!("directory synchronization failed");
                                json!({"ok":false,"error":error})
                            }
                        };
                        match thread_status.lock() {
                            Ok(mut status) => *status = result,
                            Err(_) => eprintln!("directory status unavailable"),
                        }
                    }
                    Err(_) => eprintln!("directory synchronization unavailable"),
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }).map_err(|error| format!("无法启动目录续期: {error}"))?;
    let worker = Worker { signal: sender, lock, room_lock, status };
    workers.insert(path.to_path_buf(), worker.clone());
    Ok(worker)
}

pub(super) fn schedule(path: &Path) -> Result<(), String> {
    match worker(path)?.signal.try_send(()) {
        Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(()),
        Err(mpsc::TrySendError::Disconnected(())) => Err("目录续期线程已停止".to_owned()),
    }
}

pub(super) fn sync_now(path: &Path) -> Result<Value, String> {
    let worker = worker(path)?;
    let _guard = worker.lock.lock().map_err(|_| "目录续期状态不可用".to_owned())?;
    let result = synchronize(path, &worker.room_lock);
    let status = match &result {
        Ok(value) => value.clone(),
        Err(error) => json!({"ok":false,"error":error}),
    };
    *worker.status.lock().map_err(|_| "目录续期状态不可用".to_owned())? = status;
    result
}

pub(super) fn status(path: &Path) -> Result<Value, String> {
    let worker = worker(path)?;
    let status = worker.status.lock().map_err(|_| "目录续期状态不可用".to_owned())?;
    Ok(status.clone())
}

pub(super) fn handle_room(request: Value, path: &Path) -> Result<Value, String> {
    let worker = worker(path)?;
    let _guard = worker.room_lock.lock().map_err(|_| "房间服务状态不可用".to_owned())?;
    Ok(crate::online_rooms::handle(request, path))
}

pub(super) fn remote_list(path: &Path) -> Result<Value, String> {
    let connection = database(path)?;
    let config = get_config(&connection)?.ok_or("未配置中央目录")?;
    transport::post_json(&config.directory_url, &json!({"op":"directory_list"}))
}
