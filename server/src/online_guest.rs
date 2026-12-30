//! Temporary guest identities for a TLS-verified room bridge.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

#[path = "online_guest_profile.rs"]
pub mod profile;

const TICKET_LIFETIME: Duration = Duration::from_secs(60);
type Tickets = HashMap<(PathBuf, i64), ([u8; 32], Instant)>;
static TICKETS: OnceLock<Mutex<Tickets>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuestAuth {
    NotGuest,
    Denied,
    Accepted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuestProfileApply {
    NotGuest,
    NoSnapshot,
    AlreadyApplied,
    Applied,
}

fn timestamp() -> Result<i64, String> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|error| error.to_string())?;
    i64::try_from(elapsed.as_secs()).map_err(|error| error.to_string())
}

fn connection_path(connection: &Connection) -> Result<PathBuf, String> {
    let path = connection.path().ok_or("访客数据库没有文件路径")?;
    std::fs::canonicalize(path).map_err(|error| error.to_string())
}

fn open(path: &Path) -> Result<Connection, String> {
    let db = Connection::open(path).map_err(|error| error.to_string())?;
    db.busy_timeout(Duration::from_secs(5)).map_err(|error| error.to_string())?;
    db.execute_batch("PRAGMA foreign_keys=ON").map_err(|error| error.to_string())?;
    Ok(db)
}

fn required_id(request: &Value, name: &str) -> Result<i64, String> {
    request.get(name).and_then(Value::as_u64).and_then(|value| i64::try_from(value).ok())
        .filter(|value| *value > 0).ok_or_else(|| format!("缺少或无效的 {name}"))
}

/// Validate a guest reservation before allowing an encrypted game bridge.
pub fn validate_session(request: &Value, path: &Path) -> Result<(), String> {
    let room_id = required_id(request, "room_id")?;
    let actor = required_id(request, "player_id")?;
    let session = request.get("session").and_then(Value::as_str).filter(|value| !value.is_empty())
        .ok_or("缺少 session")?;
    let db = open(path)?;
    let valid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM online_room_sessions s
         JOIN lobby_custom_rooms r ON r.room_id=s.room_id
         WHERE s.room_id=?1 AND s.actor_id=?2 AND s.session=?3 AND s.source='guest' AND s.expires_at>?4)",
        params![room_id, actor, session, timestamp()?], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if valid { Ok(()) } else { Err("房间会话已过期，请重新入房".to_owned()) }
}

fn issue_inner(request: &Value, path: &Path) -> Result<Value, String> {
    let room_id = required_id(request, "room_id")?;
    let actor = required_id(request, "player_id")?;
    let session = request.get("session").and_then(Value::as_str).filter(|value| !value.is_empty())
        .ok_or("缺少 session")?;
    let mut db = open(path)?;
    let key_path = connection_path(&db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|error| error.to_string())?;
    let now = timestamp()?;
    let old_id: i64 = tx.query_row(
        "SELECT native_id FROM online_room_sessions
         WHERE room_id=?1 AND actor_id=?2 AND session=?3 AND source='guest' AND expires_at>?4",
        params![room_id, actor, session, now], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?
        .ok_or("房间会话已过期，请重新入房")?;
    if let Some(value) = request.get("profile") {
        let snapshot = profile::decode(value.clone())?;
        let required: String = tx.query_row(
            "SELECT required FROM online_room_capabilities WHERE room_id=?1", [room_id], |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        let required: std::collections::BTreeMap<String, u32> =
            serde_json::from_str(&required).map_err(|error| error.to_string())?;
        for record in &snapshot.blueprints {
            let plan = crate::blueprint_codec::decode_static_blueprint(&record.data)
                .map_err(|_| "本地蓝图格式无效")?;
            let has_rotary = plan.plan.iter().any(|block| matches!(block.block_type,
                crate::arena::rotary::ROTARY_AXIS | crate::arena::rotary::ROTARY_CONNECTOR
                | crate::arena::rotary::ROTARY_CARRIER));
            if has_rotary && required.get(crate::arena::rotary::ROTARY_CAPABILITY)
                != Some(&crate::arena::rotary::ROTARY_PROTOCOL) {
                return Err("房间未声明蓝图所需的转轴运行能力".to_owned());
            }
        }
        let encoded = serde_json::to_string(&snapshot).map_err(|error| error.to_string())?;
        let existing: Option<String> = tx.query_row(
            "SELECT payload FROM online_guest_profile_snapshots WHERE session=?1", [session], |row| row.get(0),
        ).optional().map_err(|error| error.to_string())?;
        if existing.as_ref().is_some_and(|saved| saved != &encoded) {
            return Err("房间中的本地角色资料已固定，请重新入房后再更换".to_owned());
        }
        if existing.is_none() {
            tx.execute("INSERT INTO online_guest_profile_snapshots(session,payload,applied) VALUES(?1,?2,0)",
                params![session, encoded]).map_err(|error| error.to_string())?;
        }
    }
    let existing: Option<i64> = tx.query_row(
        "SELECT player_id FROM online_guest_roles WHERE session=?1", [session], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    let player_id = if let Some(player_id) = existing {
        if old_id != player_id { return Err("访客房间身份不一致".to_owned()); }
        player_id
    } else {
        let name: String = tx.query_row(
            "SELECT display_name FROM online_guest_profiles WHERE session=?1", [session], |row| row.get(0),
        ).map_err(|error| format!("访客资料不可用: {error}"))?;
        let mut disabled_credential = [0u8; 32];
        getrandom::fill(&mut disabled_credential).map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT INTO players(name,credential,enabled,created_at) VALUES (?1,?2,1,?3)",
            params![name, disabled_credential.as_slice(), now],
        ).map_err(|error| error.to_string())?;
        let player_id = tx.last_insert_rowid();
        let display = format!("{name} #{}", player_id);
        tx.execute("UPDATE players SET name=?2 WHERE id=?1", params![player_id, display])
            .map_err(|error| error.to_string())?;
        tx.execute("INSERT INTO online_guest_roles(player_id,session,authenticated) VALUES(?1,?2,0)",
            params![player_id, session]).map_err(|error| error.to_string())?;
        tx.execute("UPDATE lobby_custom_rooms SET owner_id=?2 WHERE room_id=?1 AND owner_id=?3",
            params![room_id, player_id, old_id]).map_err(|error| error.to_string())?;
        let changed = tx.execute(
            "UPDATE online_room_sessions SET native_id=?2 WHERE session=?1 AND source='guest' AND native_id=?3",
            params![session, player_id, old_id],
        ).map_err(|error| error.to_string())?;
        if changed != 1 { return Err("访客房间身份已变化".to_owned()); }
        player_id
    };
    let mut token = [0u8; 32];
    getrandom::fill(&mut token).map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    let mut tickets = TICKETS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "访客认证服务不可用".to_owned())?;
    let now = Instant::now();
    tickets.retain(|_, (_, expires)| *expires > now);
    tickets.insert((key_path, player_id), (token, now + TICKET_LIFETIME));
    let encoded: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(json!({"ok":true,"guest":true,"room_id":room_id,"native_player_id":player_id,
        "game_join_ready":true,"expires_in":TICKET_LIFETIME.as_secs(),
        "pairing":{"local_player_id":player_id,"local_credential":encoded}}))
}

/// Call only inside the TLS-verified, locally confirmed guest bridge.
/// Never expose this function through the ordinary plaintext room dispatcher.
pub fn issue(request: &Value, path: &Path) -> Value {
    issue_inner(request, path).unwrap_or_else(|error| {
        if error == "房间会话已过期，请重新入房" {
            json!({"ok":false,"code":"session_expired","error":error})
        } else {
            json!({"ok":false,"error":error})
        }
    })
}

/// `Denied` must never fall back to ordinary account authentication.
pub fn authenticate(connection: &Connection, player_id: i64, credential: &[u8; 32]) -> Result<GuestAuth, String> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM online_guest_roles WHERE player_id=?1)",
        [player_id], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if !exists { return Ok(GuestAuth::NotGuest); }
    let key = (connection_path(connection)?, player_id);
    let ticket = TICKETS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .map_err(|_| "访客认证服务不可用".to_owned())?.remove(&key);
    let Some((expected, expires)) = ticket else { return Ok(GuestAuth::Denied); };
    let different = expected.iter().zip(credential).fold(0u8, |difference, (a, b)| difference | (a ^ b));
    if different != 0 || expires <= Instant::now() { return Ok(GuestAuth::Denied); }
    let now = timestamp()?;
    let tx = connection.unchecked_transaction().map_err(|error| error.to_string())?;
    let changed = tx.execute(
        "UPDATE online_guest_roles SET authenticated=1 WHERE player_id=?1 AND EXISTS(
            SELECT 1 FROM online_room_sessions s JOIN lobby_custom_rooms r ON r.room_id=s.room_id
            WHERE s.session=online_guest_roles.session AND s.native_id=?1 AND s.source='guest' AND s.expires_at>?2)",
        params![player_id, now],
    ).map_err(|error| error.to_string())?;
    if changed != 1 { return Ok(GuestAuth::Denied); }
    profile::apply_in_transaction(&tx, player_id)?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(GuestAuth::Accepted)
}

/// Remove only the player recorded as the owner of this guest session.
pub(crate) fn cleanup_session(tx: &Transaction<'_>, session: &str) -> Result<bool, String> {
    let player: Option<i64> = tx.query_row(
        "SELECT player_id FROM online_guest_roles WHERE session=?1", [session], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    let Some(player) = player else {
        tx.execute("DELETE FROM online_guest_profile_snapshots WHERE session=?1", [session])
            .map_err(|error| error.to_string())?;
        tx.execute("DELETE FROM online_guest_profiles WHERE session=?1", [session])
            .map_err(|error| error.to_string())?;
        return Ok(false);
    };
    let linked_account: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM player_accounts WHERE player_id=?1)",
        [player], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if linked_account { return Err("临时访客关联了正式账号，已停止清理".to_owned()); }
    for table in [
        "player_selected_blueprints", "player_active_combat_blueprints", "player_starter_blueprints",
        "player_devices", "player_game_settings", "player_game_init_cores", "player_garage_cores",
        "player_blueprints", "player_guides", "player_stage_completions", "player_entitlements",
        "player_owned_items", "player_equipped_items", "player_currency_accounts",
        "player_gift_purchases", "player_combat_emoji", "lobby_room_ready", "lobby_room_seats",
        "lobby_room_members", "lobby_room_watchers", "lobby_online_players", "lobby_pending_joins",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE player_id=?1"), [player])
            .map_err(|error| format!("访客资料清理失败: {error}"))?;
    }
    let changed = tx.execute(
        "DELETE FROM players WHERE id=?1 AND EXISTS(
            SELECT 1 FROM online_guest_roles WHERE player_id=?1 AND session=?2)",
        params![player, session],
    ).map_err(|error| format!("访客角色清理失败: {error}"))?;
    if changed != 1 { return Err("临时访客角色不存在".to_owned()); }
    tx.execute("DELETE FROM online_guest_profiles WHERE session=?1", [session]).map_err(|error| error.to_string())?;
    tx.execute("DELETE FROM online_guest_profile_snapshots WHERE session=?1", [session])
        .map_err(|error| error.to_string())?;
    tx.execute("DELETE FROM online_guest_roles WHERE player_id=?1 AND session=?2", params![player, session])
        .map_err(|error| error.to_string())?;
    Ok(true)
}

pub(crate) fn cleanup_expired(tx: &Transaction<'_>, now: i64) -> Result<(), String> {
    let mut statement = tx.prepare(
        "SELECT g.session FROM online_guest_roles g LEFT JOIN online_room_sessions s ON s.session=g.session
         WHERE (s.session IS NULL OR s.expires_at<=?1)
           AND NOT EXISTS(SELECT 1 FROM lobby_online_players o WHERE o.player_id=g.player_id)",
    ).map_err(|error| error.to_string())?;
    let sessions = statement.query_map([now], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    drop(statement);
    for session in sessions { cleanup_with_savepoint(tx, &session)?; }
    Ok(())
}

fn cleanup_with_savepoint(tx: &Transaction<'_>, session: &str) -> Result<(), String> {
    tx.execute_batch("SAVEPOINT cleanup_guest").map_err(|error| error.to_string())?;
    if let Err(error) = cleanup_session(tx, session) {
        tx.execute_batch("ROLLBACK TO cleanup_guest; RELEASE cleanup_guest")
            .map_err(|error| error.to_string())?;
        eprintln!("temporary guest cleanup failed: {error}");
    } else {
        tx.execute_batch("RELEASE cleanup_guest").map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(crate) fn cleanup_on_restart(connection: &Connection) -> Result<(), String> {
    let mut db = open(&connection_path(connection)?)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|error| error.to_string())?;
    let mut statement = tx.prepare("SELECT session FROM online_guest_roles").map_err(|error| error.to_string())?;
    let sessions = statement.query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    drop(statement);
    for session in sessions { cleanup_with_savepoint(&tx, &session)?; }
    tx.commit().map_err(|error| error.to_string())
}
