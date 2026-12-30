//! Room-provider operations used by the native online room browser.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::lobby_rooms::{LobbyStore, ONLINE_ROOM_TTL_SECS};

#[path = "online_guest.rs"]
pub mod guest;
#[path = "online_hosted.rs"]
mod hosted;

const GRANT_LIFETIME: Duration = Duration::from_secs(60);
const SESSION_LIFETIME: i64 = 3600;
struct Grant {
    actor: u64,
    expires: Instant,
    profile_origin: Option<PathBuf>,
}
static GRANTS: OnceLock<Mutex<HashMap<String, Grant>>> = OnceLock::new();
static EMBEDDED_DATABASES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// The embedded runtime registers its own local profile database at startup.
pub fn register_embedded_database(path: &Path) -> Result<(), String> {
    let path = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    EMBEDDED_DATABASES.get_or_init(|| Mutex::new(HashSet::new()))
        .lock().map_err(|_| "本地身份服务不可用".to_owned())?.insert(path);
    Ok(())
}

fn is_embedded_database(path: &Path) -> Result<bool, String> {
    let path = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    let databases = EMBEDDED_DATABASES.get_or_init(|| Mutex::new(HashSet::new()))
        .lock().map_err(|_| "本地身份服务不可用".to_owned())?;
    Ok(databases.contains(&path))
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Called only from an authenticated native game session, in this process.
pub fn issue_grant(actor: u64) -> Result<String, String> {
    issue(actor, None)
}

pub(crate) fn issue_profile_grant(actor: u64, path: &Path) -> Result<String, String> {
    if is_embedded_database(path)? {
        return Err("本地角色请使用离线入口".to_owned());
    }
    let db = Connection::open(path).map_err(|error| error.to_string())?;
    if db.table_exists(None, "online_guest_roles").map_err(|error| error.to_string())? {
        let temporary: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM online_guest_roles WHERE player_id=?1)",
            [actor as i64], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if temporary { return Err("访客身份不可再次跨服".to_owned()); }
    }
    let origin = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    issue(actor, Some(origin))
}

fn issue(actor: u64, profile_origin: Option<PathBuf>) -> Result<String, String> {
    if actor == 0 || actor > i64::MAX as u64 {
        return Err("无效的游戏角色".to_owned());
    }
    let token = random_token()?;
    let mut grants = GRANTS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().map_err(|_| "房间认证服务不可用".to_owned())?;
    let now = Instant::now();
    grants.retain(|_, grant| grant.expires > now);
    grants.insert(token.clone(), Grant { actor, expires: now + GRANT_LIFETIME, profile_origin });
    Ok(token)
}

fn consume_grant(actor: u64, token: &str) -> Result<(), String> {
    consume(actor, token, None)
}

fn consume(actor: u64, token: &str, profile_origin: Option<&Path>) -> Result<(), String> {
    let mut grants = GRANTS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().map_err(|_| "房间认证服务不可用".to_owned())?;
    let grant = grants.remove(token);
    match grant {
        Some(grant) if grant.actor == actor && grant.expires > Instant::now()
            && grant.profile_origin.as_deref() == profile_origin => Ok(()),
        _ => Err("正式服凭证无效、已使用或已过期".to_owned()),
    }
}

fn now() -> Result<i64, String> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    i64::try_from(elapsed.as_secs()).map_err(|error| error.to_string())
}

fn number(request: &Value, name: &str) -> Result<u64, String> {
    request.get(name).and_then(Value::as_u64).filter(|value| *value > 0 && *value <= i64::MAX as u64)
        .ok_or_else(|| format!("缺少或无效的 {name}"))
}

fn string<'a>(request: &'a Value, name: &str) -> Result<&'a str, String> {
    request.get(name).and_then(Value::as_str).filter(|value| !value.is_empty())
        .ok_or_else(|| format!("缺少 {name}"))
}

fn database(path: &Path) -> Result<Connection, String> {
    LobbyStore::open(path).map_err(|error| format!("房间数据库不可用: {error:?}"))?;
    let db = Connection::open(path).map_err(|error| error.to_string())?;
    db.busy_timeout(Duration::from_secs(5)).map_err(|error| error.to_string())?;
    db.execute_batch("PRAGMA foreign_keys=ON").map_err(|error| error.to_string())?;
    Ok(db)
}

fn expire_sessions(tx: &rusqlite::Transaction<'_>, timestamp: i64) -> Result<(), String> {
    hosted::expire(tx, timestamp)?;
    tx.execute(
        "UPDATE online_room_sessions SET expires_at=?2 WHERE expires_at<=?1
         AND EXISTS(SELECT 1 FROM lobby_online_players o WHERE o.player_id=online_room_sessions.native_id)",
        params![timestamp, timestamp + SESSION_LIFETIME],
    ).map_err(|error| error.to_string())?;
    guest::cleanup_expired(tx, timestamp)?;
    tx.execute(
        "DELETE FROM online_guest_profiles WHERE session IN
         (SELECT session FROM online_room_sessions WHERE expires_at<=?1)
         AND NOT EXISTS(SELECT 1 FROM online_guest_roles g WHERE g.session=online_guest_profiles.session)", [timestamp],
    ).map_err(|error| error.to_string())?;
    tx.execute("DELETE FROM online_room_sessions WHERE expires_at<=?1
        AND NOT EXISTS(SELECT 1 FROM online_guest_roles g WHERE g.session=online_room_sessions.session)", [timestamp])
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn source<'a>(request: &'a Value, actor: u64, path: &Path) -> Result<(&'a str, bool), String> {
    let source = string(request, "source")?;
    if source != "local" && source != "server" {
        return Err("身份来源必须是 local 或 server".to_owned());
    }
    let embedded = is_embedded_database(path)?;
    if source == "server" && embedded {
        return Err("本机内置服不能将本地角色视为正式服角色".to_owned());
    }
    if source == "local" && (!embedded || request.get("guest").and_then(Value::as_bool) == Some(true)
        || request.get("grant").is_none()) {
        return Ok((source, true));
    }
    consume_grant(actor, string(request, "grant")?)?;
    Ok((source, false))
}

type Capabilities = BTreeMap<String, u32>;

fn capabilities(request: &Value, name: &str) -> Result<Capabilities, String> {
    let Some(value) = request.get(name) else { return Ok(Capabilities::new()); };
    if value.as_array().is_some_and(Vec::is_empty) {
        return Ok(Capabilities::new());
    }
    let object = value.as_object().ok_or_else(|| format!("{name} 必须是能力与版本的对象"))?;
    object.iter().map(|(name, version)| {
        let version = version.as_u64().and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value != 0).ok_or_else(|| format!("{name} 的能力版本无效"))?;
        Ok((name.clone(), version))
    }).collect()
}

fn provider_capabilities() -> Capabilities {
    BTreeMap::from([(crate::arena::rotary::ROTARY_CAPABILITY.to_owned(),
        crate::arena::rotary::ROTARY_PROTOCOL)])
}

fn check_capabilities(request: &Value, source: &str, required: &Capabilities) -> Result<(), String> {
    let available = capabilities(request, "capabilities")?;
    let provider = provider_capabilities();
    for (name, version) in required {
        if provider.get(name) != Some(version) {
            return Err(format!("房间服务不支持能力 {name} 版本 {version}"));
        }
        if available.get(name) != Some(version) {
            return Err(format!("客户端缺少能力 {name} 版本 {version}"));
        }
    }
    if let Some(mods) = request.get("mods") {
        let mods = mods.as_array().ok_or("模组声明必须是数组")?;
        for item in mods {
            let object = item.as_object().ok_or("模组声明必须包含 id 和 requires_server")?;
            let mod_id = object.get("id").and_then(Value::as_str)
                .filter(|id| !id.is_empty()).ok_or("模组缺少 id")?;
            let requires_server = object.get("requires_server").and_then(Value::as_bool)
                .ok_or("模组缺少 requires_server")?;
            let builtin_rotary = mod_id == crate::arena::rotary::ROTARY_CAPABILITY;
            if source == "local" && requires_server {
                return Err("直连房间不支持需要服务端配合的模组".to_owned());
            }
            if requires_server && (!builtin_rotary
                || required.get(crate::arena::rotary::ROTARY_CAPABILITY)
                    != Some(&crate::arena::rotary::ROTARY_PROTOCOL)) {
                return Err("房间服务未声明支持此配套模组".to_owned());
            }
        }
    }
    Ok(())
}

fn guest_id(tx: &rusqlite::Transaction<'_>) -> Result<i64, String> {
    let has_players: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='players')",
        [], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    for _ in 0..16 {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
        let id = ((u64::from_le_bytes(bytes) & ((1u64 << 61) - 1)) | (1u64 << 61)) as i64;
        let game_player: bool = if has_players {
            tx.query_row("SELECT EXISTS(SELECT 1 FROM players WHERE id=?1)", [id], |row| row.get(0))
                .map_err(|error| error.to_string())?
        } else { false };
        let used: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM online_room_sessions WHERE native_id=?1)
                 OR EXISTS(SELECT 1 FROM lobby_room_members WHERE player_id=?1)",
            [id], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if !used && !game_player { return Ok(id); }
    }
    Err("无法分配临时访客身份".to_owned())
}

fn enter(request: &Value, path: &Path, create: bool) -> Result<Value, String> {
    let actor = number(request, "player_id")?;
    let (source, guest) = source(request, actor, path)?;
    let requested = capabilities(request, "required_capabilities")?;
    let store = LobbyStore::open(path).map_err(|error| format!("房间数据库不可用: {error:?}"))?;
    let provider = store.online_provider_state().map_err(|error| format!("{error:?}"))?;
    if !provider.enabled { return Err("房间提供方未开启".to_owned()); }
    let mut db = database(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let enabled: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM online_provider WHERE singleton=1 AND enabled<>0)",
        [], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if !enabled { return Err("房间提供方未开启".to_owned()); }
    let rules = crate::server_rules::Rules::read(&tx).map_err(|e|e.to_string())?;
    if rules.maintenance_mode { return Err(rules.maintenance_message); }
    if guest && (!rules.guest_login || rules.whitelist_enabled) {
        return Err("本服不接受临时访客".into());
    }
    if create && !rules.create_rooms { return Err("本服已关闭联机建房".into()); }
    if create && !rules.public_rooms && request["public"] == true {
        return Err("本服已关闭新房间公开登记".into());
    }
    let timestamp = now()?;
    expire_sessions(&tx, timestamp)?;
    let native_id = if guest { guest_id(&tx)? } else { actor as i64 };
    if !guest {
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM online_room_sessions WHERE native_id=?1)",
            [native_id], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if active { return Err("已有房间会话，请先离开或使用重连".to_owned()); }
    }
    let room_id = if create {
        check_capabilities(request, source, &requested)?;
        hosted::create(&tx, request, hosted::Creation {
            provider_id: &provider.provider_id, source, native_id,
            requested: &requested, timestamp,
        })?
    } else {
        let room_id = number(request, "room_id")? as i64;
        let capacity: i64 = tx.query_row(
            "SELECT c.max_player_num FROM lobby_custom_rooms c
             JOIN online_room_meta m ON m.room_id=c.room_id WHERE c.room_id=?1",
            [room_id], |row| row.get(0)
        ).optional().map_err(|error| error.to_string())?.ok_or("房间不存在")?;
        let required: String = tx.query_row(
            "SELECT required FROM online_room_capabilities WHERE room_id=?1", [room_id], |row| row.get(0)
        ).optional().map_err(|error| error.to_string())?.unwrap_or_else(|| "{}".to_owned());
        let required: Capabilities = serde_json::from_str(&required).map_err(|error| error.to_string())?;
        if requested.iter().any(|(name, version)| required.get(name) != Some(version)) {
            return Err("房间未声明客户端所需的运行能力".to_owned());
        }
        check_capabilities(request, source, &required)?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM (SELECT native_id AS id FROM online_room_sessions WHERE room_id=?1
             UNION SELECT player_id AS id FROM lobby_room_members WHERE room_id=?1)",
            [room_id], |row| row.get(0)
        ).map_err(|error| error.to_string())?;
        if count >= capacity { return Err("房间已满".to_owned()); }
        room_id
    };
    if !create {
        tx.execute(
            "UPDATE lobby_custom_rooms SET owner_id=?1 WHERE room_id=?2 AND owner_id=0",
            params![native_id, room_id],
        ).map_err(|e| e.to_string())?;
    }
    let session = random_token()?;
    let server_id = if source == "local" { "local" } else { provider.provider_id.as_str() };
    let stored_source = if guest { "guest" } else { source };
    tx.execute(
        "INSERT INTO online_room_sessions (session,room_id,actor_id,native_id,source,server_id,expires_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![session, room_id, actor as i64, native_id, stored_source, server_id, timestamp + SESSION_LIFETIME]
    ).map_err(|error| format!("无法加入房间: {error}"))?;
    if guest {
        let display_name = request.get("display_name").and_then(Value::as_str).unwrap_or("访客").trim();
        if display_name.is_empty() || display_name.chars().count() > 64
            || display_name.chars().any(char::is_control) {
            return Err("访客显示名无效".to_owned());
        }
        tx.execute("INSERT INTO online_guest_profiles(session,display_name) VALUES(?1,?2)",
            params![session, display_name]).map_err(|error| error.to_string())?;
    }
    tx.commit().map_err(|error| error.to_string())?;
    let mut result = session_result(path, room_id as u64, &session, actor, false)?;
    result["native_player_id"] = json!(native_id);
    Ok(result)
}

fn occupancy(db: &Connection, room_id: u64, timestamp: i64) -> Result<i64, String> {
    db.query_row(
        "SELECT COUNT(*) FROM (
             SELECT player_id FROM lobby_room_members WHERE room_id=?1
             UNION SELECT native_id FROM online_room_sessions WHERE room_id=?1 AND expires_at>?2
         )", params![room_id as i64, timestamp], |row| row.get(0),
    ).map_err(|error| error.to_string())
}

fn session_result(path: &Path, room_id: u64, session: &str, actor: u64, refresh: bool) -> Result<Value, String> {
    let db = database(path)?;
    let timestamp = now()?;
    let entry: Option<(i64, String, String, i64)> = db.query_row(
        "SELECT native_id, source, server_id, expires_at FROM online_room_sessions
         WHERE room_id=?1 AND session=?2 AND actor_id=?3",
        params![room_id as i64, session, actor as i64],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    ).optional().map_err(|error| error.to_string())?;
    let (native_id, stored_source, server_id, expires_at) = entry.ok_or("房间会话不存在")?;
    let guest = stored_source == "guest";
    let source = if guest { "local" } else { stored_source.as_str() };
    if expires_at <= timestamp { return Err("房间会话已过期，请重新入房".to_owned()); }
    if refresh {
        db.execute("UPDATE online_room_sessions SET expires_at=?2 WHERE session=?1",
            params![session, timestamp + SESSION_LIFETIME]).map_err(|error| error.to_string())?;
    }
    let (owner, mode, map_id, capacity, public): (i64, i64, i64, i64, bool) = db.query_row(
        "SELECT c.owner_id,c.match_type,c.scene_id,c.max_player_num,m.is_public<>0
         FROM lobby_custom_rooms c JOIN online_room_meta m ON m.room_id=c.room_id WHERE c.room_id=?1",
        [room_id as i64], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))
    ).optional().map_err(|error| error.to_string())?.ok_or("房间已解散")?;
    let required: String = db.query_row(
        "SELECT required FROM online_room_capabilities WHERE room_id=?1",
        [room_id as i64], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?.unwrap_or_else(|| "{}".to_owned());
    let required: Capabilities = serde_json::from_str(&required).map_err(|error| error.to_string())?;
    let members = occupancy(&db, room_id, timestamp)?;
    Ok(json!({"ok":true,"room_id":room_id,"session":session,"owner":owner==native_id,"members":members,
        "public":public,"mode":mode,"map_id":map_id,"capacity":capacity,"source":source,
        "server_id":server_id,"profile_id":actor,"native_player_id":native_id,
        "required_capabilities":required,"capabilities":provider_capabilities(),
        "guest":guest,"game_join_ready":!guest}))
}

fn session_request(request: &Value, path: &Path) -> Result<(u64, u64, String, Value), String> {
    let room_id = number(request, "room_id")?;
    let actor = number(request, "player_id")?;
    let session = string(request, "session")?.to_owned();
    let state = session_result(path, room_id, &session, actor, true)?;
    Ok((room_id, actor, session, state))
}

fn operate(request: &Value, path: &Path) -> Result<Value, String> {
    let op = string(request, "op")?;
    let store = LobbyStore::open(path).map_err(|error| format!("房间数据库不可用: {error:?}"))?;
    match op {
        "provider" => {
            let enabled = request.get("enabled").and_then(Value::as_bool).ok_or("缺少 enabled")?;
            let state = store.set_online_provider_enabled(enabled).map_err(|error| format!("{error:?}"))?;
            Ok(json!({"ok":true,"enabled":state.enabled,"provider_id":state.provider_id}))
        }
        "status" | "provider_overview" => {
            let state = store.online_provider_state().map_err(|error| format!("{error:?}"))?;
            let mut db = database(path)?;
            let rules = crate::server_rules::Rules::read(&db).map_err(|e| e.to_string())?;
            let mut status = json!({"ok":true,"enabled":state.enabled,"provider_id":state.provider_id,
                "capabilities":provider_capabilities(),"server_name":rules.server_name,
                "startup_mode":rules.startup_mode,"create_rooms":rules.create_rooms,
                "public_rooms":rules.public_rooms,"guest_login":rules.guest_login && !rules.whitelist_enabled,
                "maintenance":rules.maintenance_mode});
            if op == "provider_overview" {
                status["rooms"] = hosted::overview(&store, &mut db)?;
            }
            Ok(status)
        }
        "host_create" | "host_public" | "host_cancel" => hosted::manage(&store, request, path),
        "create" => enter(request, path, true),
        "join" => enter(request, path, false),
        "list" => {
            let mut db = database(path)?;
            let timestamp = now()?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            expire_sessions(&tx, timestamp)?;
            tx.commit().map_err(|error| error.to_string())?;
            if store.online_provider_state().map_err(|error| format!("{error:?}"))?.enabled {
                let mut statement = db.prepare(
                    "SELECT m.room_id FROM online_room_meta m WHERE m.is_public<>0
                     AND EXISTS(SELECT 1 FROM online_room_sessions s WHERE s.room_id=m.room_id AND s.expires_at>?1)"
                ).map_err(|error| error.to_string())?;
                let ids = statement.query_map([timestamp], |row| row.get::<_, i64>(0))
                    .map_err(|error| error.to_string())?
                    .collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
                drop(statement);
                for room_id in ids {
                    store.renew_online_room_public(room_id as u64, ONLINE_ROOM_TTL_SECS)
                        .map_err(|error| format!("{error:?}"))?;
                }
            }
            let summaries = store.online_room_summaries(false, None).map_err(|error| format!("{error:?}"))?;
            let rules = crate::server_rules::Rules::read(&db).map_err(|error| error.to_string())?;
            let join = if rules.whitelist_enabled || !rules.guest_login {
                "server"
            } else {
                "provider"
            };
            let mut rooms = Vec::with_capacity(summaries.len());
            for summary in summaries {
                let required: String = db.query_row(
                    "SELECT required FROM online_room_capabilities WHERE room_id=?1",
                    [summary.room_id as i64], |row| row.get(0),
                ).optional().map_err(|error| error.to_string())?.unwrap_or_else(|| "{}".to_owned());
                let required: Capabilities = serde_json::from_str(&required).map_err(|error| error.to_string())?;
                let mut room = serde_json::to_value(&summary).map_err(|error| error.to_string())?;
                room["required_capabilities"] = json!(required);
                room["members"] = json!(occupancy(&db,summary.room_id,timestamp)?);
                room["join"] = json!(join);
                room["password_required"] = json!(store.room_password_required(summary.room_id)
                    .map_err(|error| format!("{error:?}"))?);
                rooms.push(room);
            }
            Ok(json!({"ok":true,"rooms":rooms}))
        }
        "reconnect" => {
            let (_, _, _, state) = session_request(request, path)?;
            let required = capabilities(&state, "required_capabilities")?;
            let source = string(&state, "source")?;
            check_capabilities(request, source, &required)?;
            Ok(state)
        }
        "publish" => {
            let (room_id, actor, session, state) = session_request(request, path)?;
            if state.get("owner").and_then(Value::as_bool) != Some(true) {
                return Err("只有房主可以公开或撤回房间".to_owned());
            }
            let public = request.get("public").and_then(Value::as_bool).ok_or("缺少 public")?;
            if public && !crate::server_rules::Rules::read(&database(path)?).map_err(|e|e.to_string())?.public_rooms {
                return Err("本服已关闭新房间公开登记".into());
            }
            if !store.online_provider_state().map_err(|error| format!("{error:?}"))?.enabled {
                return Err("房间提供方未开启".to_owned());
            }
            if !store.set_online_room_public(room_id, public, ONLINE_ROOM_TTL_SECS)
                .map_err(|error| format!("{error:?}"))? {
                return Err("房间不存在或提供方已停止".to_owned());
            }
            session_result(path, room_id, &session, actor, false)
        }
        "leave" => {
            let (room_id, _, session, state) = session_request(request, path)?;
            let mut db = database(path)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            let native_id = state.get("native_player_id").and_then(Value::as_i64).ok_or("房间身份无效")?;
            let in_game_room: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM lobby_room_members WHERE room_id=?1 AND player_id=?2)",
                params![room_id as i64, native_id], |row| row.get(0),
            ).map_err(|error| error.to_string())?;
            if in_game_room { return Err("请先通过游戏退出房间，再结束房间会话".to_owned()); }
            if state.get("guest").and_then(Value::as_bool) == Some(true) {
                let online: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM lobby_online_players WHERE player_id=?1)",
                    [native_id], |row| row.get(0),
                ).map_err(|error| error.to_string())?;
                if online { return Err("请先关闭访客游戏连接，再结束房间会话".to_owned()); }
                guest::cleanup_session(&tx, &session)?;
            }
            tx.execute("DELETE FROM online_room_sessions WHERE session=?1", [&session])
                .map_err(|error| error.to_string())?;
            let remaining: i64 = tx.query_row("SELECT COUNT(*) FROM online_room_sessions WHERE room_id=?1",
                [room_id as i64], |row| row.get(0)).map_err(|error| error.to_string())?;
            if remaining == 0 {
                tx.execute("DELETE FROM online_directory WHERE room_id=?1", [room_id as i64])
                    .map_err(|error| error.to_string())?;
                tx.execute("UPDATE online_room_meta SET is_public=0, expires_at=0 WHERE room_id=?1", [room_id as i64])
                    .map_err(|error| error.to_string())?;
                tx.execute("DELETE FROM lobby_custom_rooms WHERE room_id=?1
                    AND NOT EXISTS(SELECT 1 FROM lobby_room_members WHERE room_id=?1)
                    AND NOT EXISTS(SELECT 1 FROM lobby_room_watchers WHERE room_id=?1)", [room_id as i64])
                    .map_err(|error| error.to_string())?;
                tx.execute("DELETE FROM online_room_meta WHERE room_id=?1
                    AND NOT EXISTS(SELECT 1 FROM lobby_custom_rooms WHERE room_id=?1)", [room_id as i64])
                    .map_err(|error| error.to_string())?;
                tx.execute("DELETE FROM online_room_capabilities WHERE room_id=?1
                    AND NOT EXISTS(SELECT 1 FROM lobby_custom_rooms WHERE room_id=?1)", [room_id as i64])
                    .map_err(|error| error.to_string())?;
            } else if state.get("owner").and_then(Value::as_bool) == Some(true) {
                tx.execute("UPDATE lobby_custom_rooms SET owner_id=(SELECT native_id FROM online_room_sessions
                    WHERE room_id=?1 ORDER BY rowid LIMIT 1) WHERE room_id=?1", [room_id as i64])
                    .map_err(|error| error.to_string())?;
            }
            tx.commit().map_err(|error| error.to_string())?;
            Ok(json!({"ok":true,"room_id":room_id}))
        }
        _ => Err("未知的房间操作".to_owned()),
    }
}

/// The native leave acknowledgement owns the end of a non-guest seat. Guest
/// cleanup must wait until the encrypted bridge has disconnected the actor.
pub(crate) fn native_left(path: &Path, room_id: u64, actor: u64) -> Result<bool, String> {
    let session: Option<String> = {
        let db = Connection::open(path).map_err(|error| error.to_string())?;
        db.query_row(
            "SELECT session FROM online_room_sessions
             WHERE room_id=?1 AND native_id=?2 AND actor_id=?2 AND source<>'guest'",
            params![room_id as i64, actor as i64], |row| row.get(0),
        ).optional().map_err(|error| error.to_string())?
    };
    let Some(session) = session else { return Ok(false) };
    let result = crate::online_discovery::dispatch(
        json!({"op":"leave","player_id":actor,"room_id":room_id,"session":session}),
        path, true,
    );
    if result["ok"] == true || result["code"] == "session_expired" {
        Ok(true)
    } else {
        Err(result["error"].as_str().unwrap_or("房间名额未释放").to_owned())
    }
}

/// Dispatches the room operations after the network layer applies its access policy.
pub fn handle(request: Value, db_path: &Path) -> Value {
    operate(&request, db_path).unwrap_or_else(|error| {
        if matches!(error.as_str(), "房间会话不存在" | "房间会话已过期，请重新入房" | "房间已解散") {
            json!({"ok":false,"code":"session_expired","error":error})
        } else {
            json!({"ok":false,"error":error})
        }
    })
}
