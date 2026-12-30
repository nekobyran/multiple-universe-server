//! Room commands and player reports over the existing authenticated game session.
use super::*;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

const SCOPE: &str = "astracraft.private.v1";

pub(super) fn is_online_request(text: &str) -> bool {
    serde_json::from_str::<Value>(text).ok().is_some_and(|value| {
        value.get("scope").and_then(Value::as_str) == Some(SCOPE)
            && value.get("op").and_then(Value::as_str)
                .is_some_and(|op| op.starts_with("online_"))
    })
}

impl IdentityCore {
    pub(super) fn game_online_request(
        &mut self,
        game: &mut GameSession,
        text: &str,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        if text.len() > 4096 {
            return self.online_reply(actor, json!({"event":"online_error","message":"请求过长"}));
        }
        let value: Value = serde_json::from_str(text).map_err(|_| IdentityError::Protocol)?;
        let op = value.get("op").and_then(Value::as_str).unwrap_or("");
        if matches!(op, "online_room_grant" | "online_profile_grant") {
            let grant = if op == "online_profile_grant" {
                crate::online_rooms::issue_profile_grant(actor, self.store.path())
            } else {
                crate::online_rooms::issue_grant(actor)
            };
            return match grant {
                Ok(grant) => self.online_reply(actor, json!({"event":"online_room_grant", "grant":grant})),
                Err(error) => self.online_error(actor, &error),
            };
        }
        if op == "online_report_status" {
            return self.online_report_status(actor, &value);
        }
        if op == "online_enter" {
            let room_id = value.get("room_id").and_then(|id| {
                id.as_u64().or_else(|| id.as_str().and_then(|text| text.parse::<u64>().ok()))
            }).filter(|id| *id > 0 && *id <= i64::MAX as u64);
            let Some(room_id) = room_id else {
                return self.online_error(actor, "房间编号无效");
            };
            if game.phase != Phase::GameConnected || game.trial.is_some()
                || game.lobby_room_return.is_some()
                || (game.arena.is_some() && !self.is_social_lobby(game)) {
                return self.online_error(actor, "请先退出当前对局再加入房间");
            }
            let Some(lobby) = self.lobby.as_ref() else {
                return self.online_error(actor, "房间服务不可用");
            };
            match lobby.online_native_admission(room_id, game.player) {
                Ok(Some(true)) => {},
                Ok(_) => return self.online_error(actor, "房间准入无效或已过期，请重新加入"),
                Err(error) => {
                    eprintln!("room admission lookup failed: {error}");
                    return self.online_error(actor, "房间准入服务不可用");
                }
            }
            if lobby.room_password_required(room_id).map_err(IdentityError::Store)?
                && lobby.member_room(game.player).map_err(IdentityError::Store)? != Some(room_id)
                && !self.room_join_grants.get(&(room_id,actor)).is_some_and(|until| *until > Instant::now())
            {
                let password = value.get("password").and_then(Value::as_str).unwrap_or("");
                if password.is_empty() || password.chars().count() > 32
                    || !lobby.verify_room_password(room_id, password).map_err(IdentityError::Store)?
                {
                    return self.online_reply(actor, json!({
                        "event":"online_password_required", "room_id":room_id.to_string(),
                        "retry":!password.is_empty(),
                    }));
                }
                let now = Instant::now();
                self.room_join_grants.retain(|_, until| *until > now);
                self.room_join_grants.insert((room_id,actor), now + Duration::from_secs(30));
            }
            let mut payload = Vec::with_capacity(17);
            payload.extend(room_id.to_be_bytes());
            payload.extend(0u64.to_be_bytes());
            payload.push(0u8);
            return self.game_join_room_request(game, &payload);
        }
        let Some(room) = self.online_room(game)? else {
            return self.online_error(actor, "请先进入房间");
        };
        match op {
            "online_members" => self.online_member_snapshot(game, &room, value["silent"] == true),
            "online_report" => self.online_submit_report(game, &room, &value),
            "online_command" => self.online_command(game, &room, &value),
            _ => self.online_error(actor, "不支持的房间请求"),
        }
    }

    pub(in crate::identity) fn online_reply(&mut self, actor: u64, event: Value) -> Result<Vec<ClearFrame>, IdentityError> {
        self.emit_private_actions(None, Some(actor), actions::event(actor, event))
    }

    fn online_error(&mut self, actor: u64, message: &str) -> Result<Vec<ClearFrame>, IdentityError> {
        self.online_reply(actor, json!({"event":"online_error", "message":message}))
    }

    fn online_room(&self, game: &GameSession) -> Result<Option<RoomView>, IdentityError> {
        let actor = game.player.get() as u64;
        if let Some(id) = game.arena {
            return Ok(self.private_room_view(id, Some(game), None)
                .filter(|room| room.members.iter().any(|member| member.guid == actor)));
        }
        let Some(lobby) = self.lobby.as_ref() else { return Ok(None) };
        let Some(id) = lobby.member_room(game.player).map_err(IdentityError::Store)? else {
            return Ok(None);
        };
        let Some(snapshot) = lobby.snapshot(id).map_err(IdentityError::Store)? else {
            return Ok(None);
        };
        let mut members = Vec::new();
        for guid in snapshot.members {
            if guid != actor && self.online_clan_ticket(guid as i64).is_none() {
                continue;
            }
            let player = self.store.load(PlayerId::from_i64(guid as i64)).map_err(IdentityError::Store)?;
            members.push(actions::RoomMember { guid, name: player.name });
        }
        Ok(Some(RoomView { id, members }))
    }

    fn online_member_snapshot(
        &mut self, game: &GameSession, room: &RoomView, silent: bool,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let channel = if let Some(id) = game.arena {
            self.arena_chat.subscribe_history(id, actor);
            crate::social_messages::CHANNEL_SCENE
        } else {
            if let Some(social) = &mut self.social {
                social.follow_waiting_room(actor, room.id);
            }
            crate::social_messages::CHANNEL_ROOM
        };
        let members: Vec<Value> = room.members.iter().map(|member| {
            json!({"guid":member.guid.to_string(), "name":member.name})
        }).collect();
        self.online_reply(actor, json!({"event":"online_members", "members":members,
            "room_id":room.id.to_string(), "receiver":"当前房间服务器",
            "channel":channel, "silent":silent}))
    }

    fn online_command(
        &mut self,
        game: &GameSession,
        room: &RoomView,
        value: &Value,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let text = value.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.chars().count() > 256 || text.chars().any(char::is_control) {
            return self.online_error(actor, "命令格式无效");
        }
        let level = crate::admin_auth::binding_for_player_at(self.store.path(), game.player.get())
            .map_or(0, |binding| binding.admin_level());
        let rules = self.store.server_rules()
            .map_err(|error|IdentityError::Store(PlayerStoreError::Storage(error)))?;
        let mut parts = text.split_whitespace();
        match parts.next().unwrap_or("") {
            "/pvp" | "/gamerule" | "/whitelist" | "/motd" | "/maxplayers" => {
                let result = crate::rule_commands::execute(self.store.embedded_admin_connection(),actor,level,text,&rules);
                return match result {
                    Ok(message) => {
                        self.next_pvp_refresh = None;
                        self.online_reply(actor,json!({"event":"online_notice","message":message}))
                    }
                    Err(message) => self.online_error(actor,&message),
                };
            }
            "/w" if !rules.whispers => self.online_error(actor,"已关闭房间私聊"),
            "/claim" | "/spawn" if !rules.item_commands => self.online_error(actor,"已关闭物品命令"),
            "/help" => {
                let mut help = String::from("/help、/w 名称或#编号 内容、/members、/report #编号 原因、/status 编号");
                if !rules.whispers { help=help.replace("、/w 名称或#编号 内容",""); }
                help.push_str("、/motd、/pvp、/gamerule、/maxplayers");
                if level >= 3 { help.push_str("、/gamerule 规则 true|false、/whitelist on|off|list|add|remove、/maxplayers 上限"); }
                if rules.item_commands && rules.claim_kits && level >= 1 { help.push_str("、/claim #物品编号"); }
                if rules.item_commands && rules.spawn_kits && level >= 2 { help.push_str("、/spawn kit"); }
                if rules.change_hp && level >= 3 { help.push_str("、/sethp #编号 数值"); }
                self.online_reply(actor, json!({"event":"online_notice", "message":help}))
            }
            "/members" | "/list" => self.online_member_snapshot(game, room, false),
            "/w" => {
                let target = parts.next().unwrap_or("");
                let content = parts.collect::<Vec<_>>().join(" ");
                self.online_whisper(game, room, target, &content, &rules)
            }
            "/report" => {
                let target = parts.next().unwrap_or("").trim_start_matches('#');
                let reason = parts.collect::<Vec<_>>().join(" ");
                self.online_submit_report(game, room, &json!({"target_guid":target, "reason":reason}))
            }
            "/status" => {
                self.online_report_status(actor, &json!({"report_id":parts.next().unwrap_or("")}))
            }
            "/spawn" => {
                if level < 2 { return self.online_error(actor, "没有生成物品的权限"); }
                if !rules.spawn_kits { return self.online_error(actor, "已关闭生成修理包"); }
                if parts.next() != Some("kit") || parts.next().is_some() {
                    return self.online_error(actor, "用法：/spawn kit");
                }
                self.online_spawn_kit(game)
            }
            "/claim" => {
                let item = parts.next().and_then(|s| s.trim_start_matches('#').parse::<u64>().ok());
                if item.is_none() || parts.next().is_some() {
                    return self.online_error(actor, "用法：/claim #物品编号");
                }
                self.online_claim_kit(game, item.unwrap(), &rules)
            }
            "/sethp" => {
                if level < 3 { return self.online_error(actor, "没有修改数值的权限"); }
                if !rules.change_hp { return self.online_error(actor, "已关闭修改耐久"); }
                let target = parts.next().and_then(|s| s.trim_start_matches('#').parse::<u64>().ok());
                let hp = parts.next().and_then(|s| s.parse::<u16>().ok()).filter(|hp| *hp > 0);
                if parts.next().is_some() || target.is_none() || hp.is_none() {
                    return self.online_error(actor, "用法：/sethp #编号 正整数");
                }
                self.online_set_hp(game, target.unwrap(), hp.unwrap())
            }
            _ => self.online_error(actor, "未知命令，请输入 /help"),
        }
    }

    fn online_whisper(
        &mut self,
        game: &GameSession,
        room: &RoomView,
        target: &str,
        content: &str,
        rules: &crate::server_rules::Rules,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let now = unix_millis()?;
        let scope = if game.arena.is_some() { crate::penalty_gate::MuteScope::Game }
            else { crate::penalty_gate::MuteScope::Global };
        let legacy_scope = if game.arena.is_some() { "scene" } else { "lobby" };
        let room_mute = self.active_lobby_room_id(game)?.and_then(|id| self.room_mutes.get(&(id, actor)))
            .is_some_and(|until| *until > Instant::now());
        if room_mute || self.live.mutes().is_muted(actor, legacy_scope, now)
            || self.live.mutes().is_muted(actor, "private", now)
            || self.penalties.mute_remaining(game.player.get(), scope, (now / 1000) as i64).is_some()
            || self.penalties.mute_remaining(game.player.get(), crate::penalty_gate::MuteScope::Friend, (now / 1000) as i64).is_some() {
            return self.online_error(actor, "当前已被禁言");
        }
        let limit_message = format!("私聊内容需为 1 至 {} 个字", rules.whisper_max_chars);
        let (content, _) = match crate::social::validate_content(content, "") {
            Ok(value) => value,
            Err(_) => return self.online_error(actor, &limit_message),
        };
        if content.chars().count() > rules.whisper_max_chars {
            return self.online_error(actor, &limit_message);
        }
        let by_id = target.strip_prefix('#').and_then(|id| id.parse::<u64>().ok());
        let found: Vec<_> = room.members.iter().filter(|member| {
            by_id.map_or(member.name == target, |id| member.guid == id)
        }).collect();
        if found.len() != 1 || found[0].guid == actor {
            return self.online_error(actor, if found.len() > 1 { "存在同名玩家，请从成员列表选择" } else { "目标不在线或不在当前房间" });
        }
        let recipient = found[0];
        if game.arena.is_some() && self.arena_chat.recipient_blocks_sender(room.id, recipient.guid, actor) {
            return self.online_error(actor, "目标不可用，私聊未发送");
        }
        let ticket = if game.arena.is_some() {
            self.private_room_ticket(room.id, recipient.guid)
        } else {
            self.online_clan_ticket(recipient.guid as i64)
        };
        let Some(ticket) = ticket else {
            return self.online_error(actor, "目标已离线，私聊未发送");
        };
        let blocked = self.store.embedded_admin_connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM social_blocks WHERE owner_id = ?1 AND blocked_id = ?2)",
            params![recipient.guid as i64, actor as i64], |row| row.get::<_, bool>(0),
        );
        match blocked {
            Ok(false) => {},
            Ok(true) => return self.online_error(actor, "目标不可用，私聊未发送"),
            Err(error) => {
                eprintln!("room whisper block lookup failed: {error}");
                return self.online_error(actor, "私聊服务不可用，消息未发送");
            }
        }
        let sender_name = room.members.iter().find(|member| member.guid == actor)
            .map(|member| member.name.as_str()).unwrap_or("");
        let output = actions::event(recipient.guid, json!({
            "event":"online_whisper", "from":actor.to_string(), "name":sender_name, "message":content
        }));
        for delivery in output.deliveries {
            let body = crate::social_messages::encode_player_data(&delivery.json).map_err(|_| IdentityError::Protocol)?;
            self.deliver(ticket, vec![body])?;
        }
        self.online_reply(actor, json!({"event":"online_notice", "message":format!("已私聊 {}（#{}）：{}", recipient.name, recipient.guid, content)}))
    }

    fn online_submit_report(
        &mut self, game: &GameSession, room: &RoomView, value: &Value,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let rules = crate::server_rules::Rules::read(self.store.embedded_admin_connection())
            .map_err(|error| IdentityError::Store(PlayerStoreError::Storage(error)))?;
        let target = value.get("target_guid").and_then(Value::as_str)
            .and_then(|id| id.parse::<u64>().ok());
        let reason = value.get("reason").and_then(Value::as_str).unwrap_or("").trim();
        let message_id = value.get("message_id").and_then(Value::as_str).unwrap_or("").trim();
        if target.is_none_or(|id| id == actor || id > i64::MAX as u64) {
            return self.online_error(actor, "请选择同房玩家");
        }
        let reason_len = reason.chars().count();
        if reason_len < rules.report_min_chars || reason_len > 500 || reason.chars().any(char::is_control) {
            return self.online_error(actor, &format!("举报原因需为 {} 至 500 个字", rules.report_min_chars));
        }
        if message_id.len() > 128 || message_id.chars().any(char::is_control) {
            return self.online_error(actor, "举报消息编号无效");
        }
        let target = target.unwrap();
        let message = if message_id.is_empty() {
            if !room.members.iter().any(|member| member.guid == target) {
                return self.online_error(actor, "被举报玩家已不在当前房间");
            }
            None
        } else {
            let found = match game.arena {
                Some(id) => self.arena_chat.report_message(id, actor, target, message_id),
                None => self.social.as_ref().and_then(|hub| hub.waiting_message(room.id, actor, target, message_id)),
            };
            if found.is_none() {
                return self.online_error(actor, "无法核对该消息，举报未送达");
            }
            found
        };
        let evidence = json!({"room_id":room.id.to_string(), "message_id":message_id, "message":message, "receiver":"room_server"});
        let now = (unix_millis()? / 1000) as i64;
        let result = (|| -> Result<(i64, bool), crate::admin_store::StoreError> {
            let connection = self.store.embedded_admin_connection();
            crate::admin_store::ensure_schema(connection)?;
            let transaction = connection.transaction()?;
            let previous: Option<i64> = transaction.query_row(
                "SELECT id FROM admin_reports WHERE player_id=?1 AND reporter_player_id=?2 AND evidence=?3 AND (?4 <> '' OR (content=?5 AND status='open' AND created_at>=?6)) ORDER BY id DESC LIMIT 1",
                params![target as i64, actor as i64, evidence.to_string(), message_id, reason, now.saturating_sub(60)],
                |row| row.get(0),
            ).optional()?;
            let result = if let Some(id) = previous { (id, true) } else {
                let report = crate::admin_store::create_report(&transaction, target as i64, Some(actor as i64), "player", reason, &evidence, now)?;
                (report.id, false)
            };
            transaction.commit()?;
            Ok(result)
        })();
        match result {
            Ok((id, duplicate)) => self.online_reply(actor, json!({"event":"online_report", "id":id.to_string(), "duplicate":duplicate, "receiver":"当前房间服务器"})),
            Err(error) => {
                eprintln!("room report storage failed: {error:?}");
                self.online_error(actor, "举报未送达当前房间服务器，请稍后重试")
            }
        }
    }

    fn online_report_status(&mut self, actor: u64, value: &Value) -> Result<Vec<ClearFrame>, IdentityError> {
        let id = value.get("report_id").and_then(Value::as_str).and_then(|id| id.parse::<i64>().ok()).filter(|id| *id > 0);
        let Some(id) = id else { return self.online_error(actor, "举报编号无效") };
        let result = crate::admin_store::report(self.store.embedded_admin_connection(), id);
        match result {
            Ok(report) if report.reporter_player_id == Some(actor as i64) => self.online_reply(actor, json!({
                "event":"online_report_status", "id":id.to_string(), "status":report.status, "resolution":report.resolution
            })),
            Ok(_) | Err(crate::admin_store::StoreError::NotFound) => self.online_error(actor, "未找到你的举报"),
            Err(error) => { eprintln!("room report lookup failed: {error:?}"); self.online_error(actor, "暂时无法查询举报") }
        }
    }

    fn online_spawn_kit(&mut self, game: &GameSession) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let Some(room_id) = game.arena else { return self.online_error(actor, "请先进入局内") };
        let Some(room) = self.rooms.get(room_id) else { return self.online_error(actor, "房间不可用") };
        let Some(member) = room.members.get(&game.ticket).filter(|member| member.entered) else {
            return self.online_error(actor, "请先进入局内");
        };
        if room.repair_kits.len() >= 32 { return self.online_error(actor, "房间修理包已达上限"); }
        let position = member.snapshot.pos;
        let id = crate::world::next_entity_guid();
        let rooms = &self.rooms;
        self.arena_chat.prune_empty_rooms(|id| rooms.get(id).is_some());
        if !self.arena_chat.restrict_item(room_id, id) {
            return self.online_error(actor, "房间权限服务不可用，物品未生成");
        }
        let Some(room) = self.rooms.get_mut(room_id) else { return self.online_error(actor, "房间不可用") };
        room.repair_kits.push(crate::arena::RepairKit { guid:id, position, ready_at:0.0 });
        let body = crate::arena_messages::encode_create_repair_kit(id, position, [0.0,0.0,0.0,1.0], crate::arena::REPAIR_KIT_STATUS_READY);
        self.broadcast_room(room_id, body.clone(), Some(game.ticket))?;
        let mut frames = vec![encoded_response(body)];
        frames.extend(self.online_reply(actor, json!({"event":"online_notice", "message":format!("已生成局内修理包 #{id}")}))?);
        Ok(frames)
    }

    /// Call before the existing native repair-kit pickup consumes an item.
    pub(crate) fn online_can_claim_item(&self, room_id: u64, item: u64, player: PlayerId) -> bool {
        if !self.arena_chat.is_restricted_item(room_id, item) {
            return true;
        }
        // Native pickup and storage-tool pickup must enforce the same rule as /claim.
        match self.store.server_rules() {
            Ok(rules) if rules.item_commands && rules.claim_kits => {
                crate::admin_auth::binding_for_player_at(self.store.path(), player.get())
                    .is_some_and(|binding| binding.admin_level() >= 1)
            }
            Ok(_) => false,
            Err(error) => {
                eprintln!("room item permission lookup failed: {error}");
                false
            }
        }
    }

    fn online_claim_kit(
        &mut self,
        game: &GameSession,
        item: u64,
        rules: &crate::server_rules::Rules,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let Some(room_id) = game.arena else { return self.online_error(actor, "请先进入局内") };
        if !rules.claim_kits { return self.online_error(actor, "已关闭领取修理包"); }
        if !self.arena_chat.is_restricted_item(room_id, item) || !self.online_can_claim_item(room_id, item, game.player) {
            return self.online_error(actor, "没有领取该物品的权限，或物品不在当前房间");
        }
        let mut frames = self.game_request_repair_with_kit(game, &fields::encode_u64(item))?;
        if frames.is_empty() {
            return self.online_error(actor, "领取失败，请靠近可用修理包并确认处于战斗状态");
        }
        frames.extend(self.online_reply(actor, json!({"event":"online_notice", "message":"已领取修理包，修理开始"}))?);
        Ok(frames)
    }

    fn online_set_hp(&mut self, game: &GameSession, target: u64, hp: u16) -> Result<Vec<ClearFrame>, IdentityError> {
        let actor = game.player.get() as u64;
        let Some(room_id) = game.arena else { return self.online_error(actor, "请先进入局内") };
        let Some(room) = self.rooms.get_mut(room_id) else { return self.online_error(actor, "房间不可用") };
        let Some(member) = room.members.values_mut().find(|member| member.entered && !member.dismantled && member.player.id.get() as u64 == target) else {
            return self.online_error(actor, "目标不在当前场次");
        };
        if member.health.is_empty() || member.health.values().any(|block| hp > block.max_hp || block.hp == 0) {
            return self.online_error(actor, "数值超过方块上限或目标存在已损毁方块");
        }
        let mut bodies = Vec::new();
        for (key, block) in &mut member.health {
            block.hp = hp;
            bodies.push(crate::arena_messages::combat_hp(target, *key, hp));
            bodies.push(crate::arena_messages::combat_hp_status(target, *key, crate::arena::combat::hp_status(hp, block.max_hp)));
        }
        for body in &bodies { self.broadcast_room(room_id, body.clone(), Some(game.ticket))?; }
        let mut frames: Vec<_> = bodies.into_iter().map(encoded_response).collect();
        frames.extend(self.online_reply(actor, json!({"event":"online_notice", "message":"已修改目标当前方块耐久，房间结束后清除"}))?);
        Ok(frames)
    }
}
