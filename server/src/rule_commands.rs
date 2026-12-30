use crate::{admin_store, server_rules::Rules};
use rusqlite::Connection;
use serde_json::{Value, json};

pub(crate) fn execute(
    db: &mut Connection,
    actor: u64,
    level: u8,
    text: &str,
    r: &Rules,
) -> Result<String, String> {
    let words: Vec<_> = text.split_whitespace().collect();
    let game = |key: &str| match key {
        "pvp" => Some(r.pvp),
        "creative_duel_only" => Some(r.creative_duel_only),
        "whispers" => Some(r.whispers),
        "create_rooms" => Some(r.create_rooms),
        "public_rooms" => Some(r.public_rooms),
        "item_commands" => Some(r.item_commands),
        _ => None,
    };
    let query = |key: &str| {
        game(key)
            .map(|v| format!("{key} = {v}"))
            .ok_or_else(|| "未知游戏规则".to_owned())
    };
    match words.as_slice() {
        ["/motd"] => return Ok(format!("{}  {}", r.server_name, r.motd)),
        ["/pvp"] => return query("pvp"),
        ["/gamerule", key] => return query(key),
        ["/gamerule"] => {
            return Ok("pvp、creative_duel_only、whispers、item_commands、create_rooms、public_rooms".to_owned());
        }
        ["/maxplayers"] => {
            return Ok(if r.max_players == 0 {
                "未限制在线人数".into()
            } else {
                format!("在线上限 {}", r.max_players)
            });
        }
        _ => {}
    }
    if level < 3 {
        return Err("仅服主可以管理服务器规则".into());
    }
    let switch = |s: &str| match s {
        "true" | "on" => Ok(true),
        "false" | "off" => Ok(false),
        _ => Err("请输入 true 或 false".to_owned()),
    };
    let (category, key, value) = match words.as_slice() {
        ["/pvp", v] => ("game", "pvp", json!(switch(v)?)),
        ["/gamerule", key, v] if game(key).is_some() => ("game", *key, json!(switch(v)?)),
        ["/maxplayers", n] => (
            "general",
            "max_players",
            json!(n.parse::<u16>().map_err(|_| "在线上限应为 0 到 256")?),
        ),
        ["/whitelist", "list"] => {
            return Ok(format!("白名单 {}  {:?}", r.whitelist_enabled, r.whitelist));
        }
        ["/whitelist", v] => ("login", "whitelist_enabled", json!(switch(v)?)),
        ["/whitelist", op, id] if matches!(*op, "add" | "remove") => {
            let id = id
                .trim_start_matches('#')
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("请输入玩家编号")?;
            let mut ids = r.whitelist.clone();
            ids.retain(|n| *n != id);
            if *op == "add" {
                ids.push(id);
            }
            ("login", "whitelist", json!(ids))
        }
        _ => {
            return Err(
                "用法 /gamerule 规则 true|false 或 /whitelist on|off|list|add 编号|remove 编号"
                    .into(),
            );
        }
    };
    let mut changes = serde_json::Map::new();
    changes.insert(key.to_owned(), value.clone());
    Rules::validate(category, &changes).map_err(|_| "规则值超出范围")?;
    let name = format!("player-{actor}");
    let now = crate::penalty_gate::now_seconds();
    admin_store::ensure_schema(db).map_err(|_| "服务器设置不可用")?;
    admin_store::put_settings(db, category, &changes, &name, now).map_err(|_| "保存规则失败")?;
    admin_store::audit(
        db,
        &name,
        "owner",
        "settings.update",
        &format!("settings:{category}"),
        &json!({"keys":[key]}),
        now,
    )
    .map_err(|_| "规则已保存，但审计写入失败")?;
    Ok(if let Value::Array(ids) = value {
        format!("已保存 {} 个白名单编号", ids.len())
    } else {
        format!("{key} = {value}")
    })
}


