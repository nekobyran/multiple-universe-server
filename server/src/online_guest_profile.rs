//! A guest's selected local blueprints, copied only for the active room.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::GuestProfileApply;

const COMBAT_GARAGE_MODES: [u32; 6] = [17, 4, 1, 18, 10, 5];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub blueprints: Vec<SnapshotBlueprint>,
    pub selected: Vec<(u32, u32)>,
    pub active: Option<u32>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotBlueprint {
    pub id: u32,
    pub data: Vec<u8>,
}

/// Called locally after the game session supplies its one-use grant.
/// The returned snapshot must only be sent through the verified TLS bridge.
pub fn export_local(request: &Value, path: &Path) -> Result<Value, String> {
    if !super::super::is_embedded_database(path)? {
        return Err("只能导出本机内置服角色资料".to_owned());
    }
    let actor = request.get("player_id").and_then(Value::as_u64)
        .filter(|value| *value > 0 && *value <= i64::MAX as u64).ok_or("角色编号无效")?;
    let grant = request.get("grant").and_then(Value::as_str).ok_or("缺少角色凭证")?;
    super::super::consume_grant(actor, grant)?;
    selected_blueprints(actor, path)
}

/// This operation is only dispatched by the confirmed TLS provider, never by
/// the public directory or by the plain HTTP room API.
pub(crate) fn export_registered(request: &Value, path: &Path) -> Result<Value, String> {
    let actor = request.get("player_id").and_then(Value::as_u64).ok_or("缺少角色编号")?;
    let token = request.get("grant").and_then(Value::as_str).ok_or("缺少角色授权")?;
    let origin = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    super::super::consume(actor, token, Some(&origin))?;
    selected_blueprints(actor, path)
}

fn selected_blueprints(actor: u64, path: &Path) -> Result<Value, String> {
    let db = Connection::open(path).map_err(|error| error.to_string())?;
    let mut statement = db.prepare(
        "SELECT b.blueprint_id,b.native_data FROM player_blueprints b WHERE b.player_id=?1
         AND (EXISTS(SELECT 1 FROM player_selected_blueprints s
                     WHERE s.player_id=b.player_id AND s.blueprint_id=b.blueprint_id)
           OR EXISTS(SELECT 1 FROM player_active_combat_blueprints a
                     WHERE a.player_id=b.player_id AND a.blueprint_id=b.blueprint_id))
         ORDER BY b.blueprint_id",
    ).map_err(|error| error.to_string())?;
    let blueprints = statement.query_map([actor as i64], |row| Ok(SnapshotBlueprint {
        id: row.get(0)?, data: row.get(1)?,
    })).map_err(|error| error.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    drop(statement);
    let mut statement = db.prepare(
        "SELECT garage_mode,blueprint_id FROM player_selected_blueprints WHERE player_id=?1 ORDER BY garage_mode",
    ).map_err(|error| error.to_string())?;
    let selected = statement.query_map([actor as i64], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|error| error.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    drop(statement);
    let active = db.query_row(
        "SELECT blueprint_id FROM player_active_combat_blueprints WHERE player_id=?1",
        [actor as i64], |row| row.get(0),
    ).optional().map_err(|error| error.to_string())?;
    serde_json::to_value(Snapshot { blueprints, selected, active }).map_err(|error| error.to_string())
}

pub(crate) fn decode(value: Value) -> Result<Snapshot, String> {
    let snapshot: Snapshot = serde_json::from_value(value).map_err(|error| format!("本地角色资料无效: {error}"))?;
    if snapshot.blueprints.len() > 120 || snapshot.selected.len() > 120 {
        return Err("本地蓝图数量过多".to_owned());
    }
    let mut total = 0usize;
    let mut blueprint_modes = BTreeMap::new();
    for record in &snapshot.blueprints {
        total = total.checked_add(record.data.len()).ok_or("本地蓝图过大")?;
        if total > 1024 * 1024 { return Err("本地蓝图过大".to_owned()); }
        if blueprint_modes.insert(record.id, crate::blueprints::garage_mode(record.id)).is_some() {
            return Err("本地蓝图编号重复".to_owned());
        }
        let decoded = crate::blueprint_codec::decode_static_blueprint(&record.data)
            .map_err(|_| "本地蓝图格式无效")?;
        if decoded.id != record.id { return Err("本地蓝图编号不一致".to_owned()); }
    }
    let mut selected_modes = BTreeSet::new();
    for &(mode, blueprint_id) in &snapshot.selected {
        if !selected_modes.insert(mode) {
            return Err("本地车库选择重复".to_owned());
        }
        if blueprint_modes.get(&blueprint_id) != Some(&mode) {
            return Err("本地车库选择与蓝图不匹配".to_owned());
        }
    }
    if let Some(blueprint_id) = snapshot.active {
        let mode = blueprint_modes.get(&blueprint_id).ok_or("当前战斗蓝图不在本地快照中")?;
        if !COMBAT_GARAGE_MODES.contains(mode) {
            return Err("当前战斗蓝图的车库类型无效".to_owned());
        }
    }
    Ok(snapshot)
}

/// Copy the pending snapshot to its temporary guest player and consume it once.
/// The caller owns the transaction so authentication and application commit
/// together, and a cleanup can never touch an ordinary account.
pub(super) fn apply_in_transaction(
    tx: &Transaction<'_>,
    player_id: i64,
) -> Result<GuestProfileApply, String> {
    let role: Option<(String, i64)> = tx
        .query_row(
            "SELECT session, authenticated FROM online_guest_roles WHERE player_id=?1",
            [player_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((session, authenticated)) = role else {
        return Ok(GuestProfileApply::NotGuest);
    };
    let linked_account: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM player_accounts WHERE player_id=?1)",
            [player_id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if linked_account {
        return Err("临时访客关联了正式账号，已停止应用蓝图".to_owned());
    }
    if authenticated == 0 {
        return Err("访客尚未完成认证".to_owned());
    }
    let pending: Option<(String, i64)> = tx
        .query_row(
            "SELECT payload, applied FROM online_guest_profile_snapshots WHERE session=?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((payload, applied)) = pending else {
        return Ok(GuestProfileApply::NoSnapshot);
    };
    if applied != 0 {
        return Ok(GuestProfileApply::AlreadyApplied);
    }
    let value: Value = serde_json::from_str(&payload).map_err(|error| error.to_string())?;
    let snapshot = decode(value)?;
    let updated_at = super::timestamp()?.saturating_mul(1000);

    // Imported records belong to the guest snapshot, not to the server's
    // refreshed starter template.
    tx.execute("DELETE FROM player_starter_blueprints WHERE player_id=?1", [player_id])
        .map_err(|error| error.to_string())?;
    for record in &snapshot.blueprints {
        tx.execute(
            "INSERT INTO player_blueprints
                 (player_id, blueprint_id, garage_mode, native_data, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(player_id, blueprint_id) DO UPDATE SET
                 garage_mode=excluded.garage_mode,
                 native_data=excluded.native_data,
                 updated_at=excluded.updated_at",
            params![
                player_id,
                i64::from(record.id),
                i64::from(crate::blueprints::garage_mode(record.id)),
                record.data,
                updated_at
            ],
        )
        .map_err(|error| format!("访客蓝图写入失败: {error}"))?;
    }
    tx.execute("DELETE FROM player_selected_blueprints WHERE player_id=?1", [player_id])
        .map_err(|error| error.to_string())?;
    tx.execute("DELETE FROM player_active_combat_blueprints WHERE player_id=?1", [player_id])
        .map_err(|error| error.to_string())?;
    for &(mode, blueprint_id) in &snapshot.selected {
        tx.execute(
            "INSERT INTO player_selected_blueprints(player_id, garage_mode, blueprint_id)
             VALUES (?1, ?2, ?3)",
            params![player_id, i64::from(mode), i64::from(blueprint_id)],
        )
        .map_err(|error| format!("访客车库选择写入失败: {error}"))?;
    }
    if let Some(blueprint_id) = snapshot.active {
        tx.execute(
            "INSERT INTO player_active_combat_blueprints(player_id, blueprint_id)
             VALUES (?1, ?2)",
            params![player_id, i64::from(blueprint_id)],
        )
        .map_err(|error| format!("访客战斗蓝图写入失败: {error}"))?;
    }
    let changed = tx
        .execute(
            "UPDATE online_guest_profile_snapshots SET applied=1
             WHERE session=?1 AND applied=0",
            [&session],
        )
        .map_err(|error| error.to_string())?;
    if changed != 1 {
        return Err("访客蓝图快照状态已变化".to_owned());
    }
    Ok(GuestProfileApply::Applied)
}

/// Apply a pending snapshot outside authentication, used by explicit repair
/// and verification paths. Authentication already applies it atomically.
pub(crate) fn apply(connection: &Connection, player_id: i64) -> Result<GuestProfileApply, String> {
    let tx = connection.unchecked_transaction().map_err(|error| error.to_string())?;
    let result = apply_in_transaction(&tx, player_id)?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(result)
}
