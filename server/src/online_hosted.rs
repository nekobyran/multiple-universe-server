//! A server can reserve a real, empty room without impersonating a player.
//! Owner 0 exists only until the first successful seat reservation.
use super::*;

const RESERVED_SECONDS: i64 = 30 * 60;

pub(super) struct Creation<'a> {
    pub provider_id: &'a str,
    pub source: &'a str,
    pub native_id: i64,
    pub requested: &'a Capabilities,
    pub timestamp: i64,
}

pub(super) fn create(
    tx: &rusqlite::Transaction<'_>,
    request: &Value,
    context: Creation<'_>,
) -> Result<i64, String> {
    let Creation {
        provider_id,
        source,
        native_id,
        requested,
        timestamp,
    } = context;
    let mode = u16::try_from(number(request, "mode")?).map_err(|_| "玩法编号无效")?;
    let map = match mode {
        301 => request
            .get("map_id")
            .and_then(Value::as_u64)
            .and_then(crate::world::creative_custom_scene)
            .map(u64::from)
            .ok_or("请选择可用的创造地图")?,
        _ => {
            let map = number(request, "map_id")?;
            let expected =
                crate::arena_messages::private_match_scene(mode).ok_or("服务器不支持此玩法")?;
            if map != u64::from(expected) {
                return Err("地图与玩法不匹配".to_owned());
            }
            map
        }
    };
    let capacity = number(request, "capacity")?;
    if !(2..=100).contains(&capacity) {
        return Err("房间人数上限无效".to_owned());
    }
    let room_id: i64 = tx
        .query_row(
            "SELECT MAX(COALESCE(MAX(room_id), 100000) + 1, 100001) FROM lobby_custom_rooms",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO lobby_custom_rooms
            (room_id, owner_id, match_type, scene_id, max_player_num, room_settings, ban_type_ids, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, '[]', '[]', ?6)",
        params![room_id, native_id, mode, map as i64, capacity as i64, timestamp]
    ).map_err(|error| error.to_string())?;
    let required = serde_json::to_string(requested).map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO online_room_capabilities(room_id, required) VALUES(?1,?2)",
        params![room_id, required],
    )
    .map_err(|error| error.to_string())?;
    let public = request
        .get("public")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ttl = if native_id == 0 {
        RESERVED_SECONDS
    } else {
        ONLINE_ROOM_TTL_SECS as i64
    };
    let expires_at = if public { timestamp + ttl } else { 0 };
    tx.execute(
        "INSERT INTO online_room_meta
            (room_id, provider_id, source, is_public, expires_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![
            room_id,
            provider_id,
            source,
            public as i64,
            expires_at,
            timestamp
        ],
    )
    .map_err(|error| error.to_string())?;
    if public {
        tx.execute(
            "INSERT INTO online_directory (provider_id,room_id,source,mode,map_id,capacity,members,expires_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![provider_id, room_id, source, mode, map as i64, capacity as i64, i64::from(native_id != 0), expires_at, timestamp]
        ).map_err(|error| error.to_string())?;
    }
    Ok(room_id)
}

fn remove(tx: &rusqlite::Transaction<'_>, id: i64) -> Result<(), String> {
    let changed = tx
        .execute(
            "DELETE FROM lobby_custom_rooms WHERE owner_id=0 AND room_id=?1
         AND EXISTS(SELECT 1 FROM online_room_meta WHERE room_id=?1)
         AND NOT EXISTS(SELECT 1 FROM online_room_sessions WHERE room_id=?1)",
            [id],
        )
        .map_err(|e| e.to_string())?;
    if changed != 1 {
        return Err("该房间已被接管或已到期".into());
    }
    for sql in [
        "DELETE FROM online_directory WHERE room_id=?1",
        "DELETE FROM online_room_capabilities WHERE room_id=?1",
        "DELETE FROM online_room_meta WHERE room_id=?1",
    ] {
        tx.execute(sql, [id]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn expire(tx: &rusqlite::Transaction<'_>, timestamp: i64) -> Result<(), String> {
    let mut stmt = tx
        .prepare(
            "SELECT c.room_id FROM lobby_custom_rooms c
         JOIN online_room_meta m ON c.room_id=m.room_id
         WHERE c.owner_id=0 AND c.created_at<=?1",
        )
        .map_err(|e| e.to_string())?;
    let expired = stmt
        .query_map([timestamp - RESERVED_SECONDS], |row| row.get::<_, i64>(0))
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for id in expired {
        remove(tx, id)?;
    }
    Ok(())
}

pub(super) fn overview(store: &LobbyStore, db: &mut Connection) -> Result<Value, String> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    expire(&tx, now()?)?;
    let reserved = {
        let mut stmt = tx
            .prepare("SELECT room_id, created_at FROM lobby_custom_rooms WHERE owner_id=0")
            .map_err(|e| e.to_string())?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .map_err(|e| e.to_string())?
    };
    tx.commit().map_err(|e| e.to_string())?;
    let mut rooms = Vec::new();
    for room in store
        .online_room_summaries(true, None)
        .map_err(|e| format!("{e:?}"))?
    {
        let mut item = json!(room);
        if let Some(created) = reserved.get(&room.room_id) {
            item["reserved_until"] = json!(created + RESERVED_SECONDS);
        } else if room.members == 0 {
            continue;
        }
        rooms.push(item);
    }
    Ok(Value::Array(rooms))
}

pub(super) fn manage(store: &LobbyStore, request: &Value, path: &Path) -> Result<Value, String> {
    let op = string(request, "op")?;
    let timestamp = now()?;
    let mut db = database(path)?;
    let provider = store
        .online_provider_state()
        .map_err(|e| format!("{e:?}"))?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    expire(&tx, timestamp)?;
    let rules = crate::server_rules::Rules::read(&tx).map_err(|e| e.to_string())?;
    let public = request
        .get("public")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if public && !rules.public_rooms {
        return Err("本服已关闭公开登记".into());
    }
    if (public || op == "host_create") && !provider.enabled {
        return Err("请先开启房间服务".into());
    }
    let room_id = if op == "host_create" {
        if !rules.create_rooms {
            return Err("本服已关闭新建房间".into());
        }
        if rules.maintenance_mode {
            return Err(rules.maintenance_message);
        }
        if !matches!(number(request, "mode")?, 301 | 702 | 703 | 602 | 1004)
            || !matches!(number(request, "capacity")?, 2 | 4 | 6)
        {
            return Err("请选择支持的自建房玩法和人数".into());
        }
        let source = if is_embedded_database(path)? {
            "local"
        } else {
            "server"
        };
        create(
            &tx,
            request,
            Creation {
                provider_id: &provider.provider_id,
                source,
                native_id: 0,
                requested: &Capabilities::new(),
                timestamp,
            },
        )?
    } else {
        let id = number(request, "room_id")? as i64;
        if op == "host_cancel" {
            remove(&tx, id)?;
        } else {
            let changed = tx
                .execute(
                    "UPDATE online_room_meta SET is_public=?1,
                 expires_at=CASE WHEN ?1 THEN created_at+?2 ELSE 0 END, updated_at=?3
                 WHERE room_id=?4 AND EXISTS(
                    SELECT 1 FROM lobby_custom_rooms WHERE room_id=?4 AND owner_id=0)",
                    params![public, RESERVED_SECONDS, timestamp, id],
                )
                .map_err(|e| e.to_string())?;
            if changed != 1 {
                return Err("该房间已被接管或已到期".into());
            }
            if public {
                tx.execute("INSERT OR REPLACE INTO online_directory
                    (provider_id,room_id,source,mode,map_id,capacity,members,expires_at,updated_at)
                    SELECT m.provider_id,m.room_id,m.source,c.match_type,c.scene_id,c.max_player_num,
                        0,m.expires_at,m.updated_at FROM online_room_meta m
                    JOIN lobby_custom_rooms c ON m.room_id=c.room_id WHERE m.room_id=?1", [id]
                ).map_err(|e|e.to_string())?;
            } else {
                tx.execute("DELETE FROM online_directory WHERE room_id=?1", [id])
                    .map_err(|e| e.to_string())?;
            }
        }
        id
    };
    tx.commit().map_err(|e| e.to_string())?;
    Ok(json!({"ok":true,"room_id":room_id,"public":public}))
}
