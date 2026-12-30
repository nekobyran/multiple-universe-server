//! Private solo challenges reached from the persistent social lobby.
//!
//! Integration uses the existing Game2002 string report and native scene
//! handoff. These challenges are private-server rules, not original modes.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::{GameSession, IdentityCore, IdentityError, LobbyRoomReturn, Phase};
use crate::arena::{MemberId, RoomId};
use crate::wire::ClearFrame;

// The original test-drive scene enters directly with a tank and does not open
// the combat blueprint chooser or the death-match ranking interface.
const MATCH_TYPE: u16 = 401;
const BOSS_TANK: u32 = 61000;
const PREPARE_TIME: Duration = Duration::from_secs(10);
const SPAWN_PROTECTION: Duration = Duration::from_secs(5);
const RETURN_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum ChallengeKind {
    Boss,
    Spar,
}

impl ChallengeKind {
    fn objective(self) -> &'static str {
        match self {
            Self::Boss => "Boss 关卡：击毁敌方核心获胜，自己的核心被击毁则失败。",
            Self::Spar => "人机对练：击毁对手核心获胜，自己的核心被击毁则失败。",
        }
    }

    fn result(self, won: bool) -> &'static str {
        match (self, won) {
            (Self::Boss, true) => "Boss 关卡胜利，即将返回联机大厅。",
            (Self::Boss, false) => "Boss 关卡失败，即将返回联机大厅。",
            (Self::Spar, true) => "人机对练胜利，即将返回联机大厅。",
            (Self::Spar, false) => "人机对练失败，即将返回联机大厅。",
        }
    }
}

struct Challenge {
    kind: ChallengeKind,
    ticket: MemberId,
    player: u64,
    enemy: Option<u64>,
    ready_since: Option<Instant>,
    self_destructed: bool,
    return_at: Option<Instant>,
}

#[derive(Default)]
pub(super) struct LobbyChallenges {
    pending: BTreeMap<MemberId, ChallengeKind>,
    rooms: BTreeMap<RoomId, Challenge>,
}

#[derive(Clone, Copy)]
enum Request {
    Start(ChallengeKind),
    Return,
}

fn request(text: &str) -> Option<Request> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("scope")?.as_str()? != "astracraft.private.v1" {
        return None;
    }
    match value.get("op")?.as_str()? {
        "lobby_boss" => Some(Request::Start(ChallengeKind::Boss)),
        "lobby_spar" => Some(Request::Start(ChallengeKind::Spar)),
        "lobby_return" => Some(Request::Return),
        _ => None,
    }
}

fn core_alive(health: &BTreeMap<u32, crate::arena::combat::BlockHealth>) -> bool {
    health.values().any(|block| {
        crate::arena::combat::is_core(block.block_type) && block.hp > 0
    })
}

impl IdentityCore {
    /// Call before the ordinary Game2002 handler. `None` leaves unrelated
    /// private actions and native reports unchanged.
    pub(super) fn game_lobby_challenge_request(
        &mut self,
        game: &mut GameSession,
        payload: &[u8],
    ) -> Result<Option<Vec<ClearFrame>>, IdentityError> {
        let mut input = super::Reader::new(payload);
        let text = input.string()?;
        input.finish()?;
        let Some(request) = std::str::from_utf8(&text).ok().and_then(request) else {
            return Ok(None);
        };
        let frames = match request {
            Request::Start(kind) => {
                if !self.is_social_lobby(game) || game.lobby_room_return.is_some() {
                    vec![Self::combat_string_frame("请先进入联机大厅再开始挑战。")?]
                } else if !game.arena.and_then(|id| self.rooms.get(id))
                    .and_then(|room| room.members.get(&game.ticket))
                    .is_some_and(|member| {
                        let [x, _, z, _] = crate::world::LOBBY_GATE;
                        let pos = member.snapshot.pos;
                        // The client shows the prompt at 245. Allow one short network delay.
                        member.entered && (pos[0] - x).hypot(pos[2] - z) <= 265.0
                    })
                {
                    vec![Self::combat_string_frame("请走到大厅光圈内再开始挑战。")?]
                } else {
                    let frames = self.game_scene_leave(game, &[])?;
                    self.lobby_challenges.pending.insert(game.ticket, kind);
                    game.lobby_room_return = Some(LobbyRoomReturn::Match(MATCH_TYPE));
                    frames
                }
            }
            Request::Return => {
                if game.arena.is_some_and(|id| self.lobby_challenges.rooms.contains_key(&id)) {
                    self.game_lobby_challenge_scene_leave(game, &[])?
                } else {
                    vec![Self::combat_string_frame("当前没有进行中的大厅挑战。")?]
                }
            }
        };
        Ok(Some(frames))
    }

    /// Call at the start of `start_requested_match`, before normal matching.
    /// The high bit reserves a per-player party scope and never appears on the
    /// wire. Existing room allocation destroys it when its last member leaves.
    pub(super) fn start_lobby_challenge(
        &mut self,
        game: &mut GameSession,
        match_type: u16,
    ) -> Result<Option<Vec<ClearFrame>>, IdentityError> {
        if match_type != MATCH_TYPE {
            return Ok(None);
        }
        let Some(kind) = self.lobby_challenges.pending.remove(&game.ticket) else {
            return Ok(None);
        };
        let selected = match self.store.active_combat_blueprint(game.player)
            .map_err(IdentityError::Store)?
        {
            Some(index) => self.stored_plan(game.player, index)?,
            None => self.config.starter_blueprint.clone(),
        };
        let selected = self.bind_combat_entry_plan(selected);
        let selected = crate::arena::instantiate_blueprint(&selected);
        let health = self.config.combat.initial_health(
            crate::blueprints::garage_mode(selected.id), &selected,
        ).map_err(|_| IdentityError::Protocol)?;
        let scope = (game.player.get() as u64) | (1u64 << 63);
        let mut frames = self.game_match_enter(game, MATCH_TYPE, Some((scope, None, Some(5))))?;
        if let Some(room_id) = game.arena {
            // Test-drive normally picks garage 2. Use the player's selected
            // combat vehicle before Game4 publishes the local tank instead.
            let member = self.rooms.get_mut(room_id)
                .and_then(|room| room.members.get_mut(&game.ticket))
                .ok_or(IdentityError::WrongPhase)?;
            member.plan = selected.clone();
            member.repair_plan = selected.clone();
            member.respawn_plan = selected;
            member.health = health;
            // The earlier entry preparation used the test-drive garage. Its
            // shield frames name that discarded plan's blocks, so replace
            // them with the selected combat vehicle's own shield states.
            frames.retain(|frame| {
                crate::wire::decode_message_id(&frame.body).map(|(id, _)| id) != Some(303)
            });
            frames.extend(crate::arena::combat::shield_spawn_frames(
                game.player.get() as u64, &member.plan,
            ).into_iter().map(super::encoded_response));
            self.lobby_challenges.rooms.insert(room_id, Challenge {
                kind,
                ticket: game.ticket,
                player: game.player.get() as u64,
                enemy: None,
                ready_since: None,
                self_destructed: false,
                return_at: None,
            });
        } else {
            frames.push(Self::combat_string_frame("挑战场景创建失败，正在返回联机大厅。")?);
            frames.extend(self.start_requested_match(game, 0)?);
        }
        Ok(Some(frames))
    }

    /// Replace the ordinary Game1021 dispatch with this wrapper, so both the
    /// native leave button and `lobby_return` return to the social scene.
    pub(super) fn game_lobby_challenge_scene_leave(
        &mut self,
        game: &mut GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let challenge = game.arena.filter(|id| self.lobby_challenges.rooms.contains_key(id));
        let frames = self.game_scene_leave(game, payload)?;
        if let Some(room_id) = challenge
            && game.arena.is_none()
        {
            self.lobby_challenges.rooms.remove(&room_id);
            game.lobby_room_return = Some(LobbyRoomReturn::Match(0));
        }
        Ok(frames)
    }

    /// Test-drive rooms do not own arena respawn/settlement rules. Keep the
    /// native control requests scoped to the challenge instead of routing them
    /// to a nonexistent infinite-arena state machine.
    pub(super) fn game_lobby_challenge_rules(
        &mut self,
        game: &mut GameSession,
        message_id: u16,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let Some(room_id) = game.arena.filter(|id| self.lobby_challenges.rooms.contains_key(id)) else {
            return self.game_arena_rules(game, message_id, payload);
        };
        if message_id == 3026 {
            if !payload.is_empty() {
                return Err(IdentityError::Protocol);
            }
            if let Some(challenge) = self.lobby_challenges.rooms.get_mut(&room_id)
                && challenge.enemy.is_some()
                && challenge.ticket == game.ticket
            {
                challenge.self_destructed = true;
            }
        } else {
            crate::arena_infinite::decode_request(message_id, payload)
                .ok_or(IdentityError::Protocol)?;
        }
        Ok(Vec::new())
    }

    /// Call first from `reconcile_room_bots_at`. Challenge opponents are not
    /// affected by ordinary matchmaking population or its ten-minute timer.
    pub(super) fn reconcile_lobby_challenge_bots(
        &mut self,
        room_id: RoomId,
        local: Option<MemberId>,
    ) -> Result<Option<Vec<Vec<u8>>>, IdentityError> {
        let Some(challenge) = self.lobby_challenges.rooms.get(&room_id) else {
            return Ok(None);
        };
        if local.is_none() {
            return Ok(Some(Vec::new()));
        }
        if challenge.enemy.is_none() {
            return Ok(Some(vec![Self::combat_string_frame(
                "正在等待战车完成同步，随后开始 10 秒准备。",
            )?.body]));
        }
        let room = self.rooms.get(room_id).ok_or(IdentityError::WrongPhase)?;
        let mut frames = room.bots.entry_frames(&self.config.combat)
            .map_err(|_| IdentityError::Protocol)?;
        frames.extend(room.bots.initial_physics_frames());
        Ok(Some(frames))
    }

    fn spawn_lobby_challenge_enemy(&mut self, room_id: RoomId) -> Result<Vec<Vec<u8>>, IdentityError> {
        let challenge = self.lobby_challenges.rooms.get(&room_id)
            .ok_or(IdentityError::WrongPhase)?;
        let kind = challenge.kind;
        let ticket = challenge.ticket;
        let catalog = &self.config.combat;
        let room = self.rooms.get_mut(room_id).ok_or(IdentityError::WrongPhase)?;
        let member = room.members.get(&ticket).ok_or(IdentityError::WrongPhase)?;
        let player_pose = member.snapshot;
        {
            let template = match kind {
                ChallengeKind::Boss => crate::world::recovered_tank_blueprint(BOSS_TANK)
                    .ok_or(IdentityError::Protocol)?,
                ChallengeKind::Spar => crate::arena_bot_runtime::original_bot_blueprint(),
            };
            let garage = crate::blueprints::garage_mode(template.id);
            let mut policy = Self::bot_spawn_policy(
                room, &template, catalog, garage, 1,
                self.config.arena_collision_id,
                self.bot_preferred_distance, self.bot_distance_tolerance,
                false, Vec::new(),
            )?;
            policy.initial = player_pose;
            policy.spawn_offsets = vec![[0.0, 0.0, 150.0]];
            let enemy = match kind {
                ChallengeKind::Boss => {
                    // Original stage template 61000 is a large armed vehicle.
                    // Its placement and the one-core victory rule are private.
                    let mut position = player_pose.pos;
                    position[2] += 150.0;
                    let probe = [position[0], player_pose.pos[1] + 40.0, position[2]];
                    let floor = room.geometry.as_ref().and_then(|geometry| geometry.ground_under(probe))
                        .or_else(|| self.scene_ground.profile((room.scene_id() & 0xff) as u16)
                            .and_then(|profile| profile.ground_below(probe[0], probe[2], probe[1])))
                        .unwrap_or(player_pose.pos[1] - crate::world::TANK_REST_CLEARANCE);
                    position[1] = floor + 35.0;
                    let slot = crate::arena_bot_runtime::BotSpawnSlot {
                        plan: template,
                        pos: position,
                        rotation: [0.0, 0.0, 0.0, 1.0],
                        entry: crate::arena_bots::BotRobotEntry {
                            type_id: 54002,
                            npc_id: u64::from(BOSS_TANK),
                            team_id: 0,
                            col_id: self.config.arena_collision_id,
                            enable_master: 1,
                            enable_team: 0,
                        },
                    };
                    policy.initial.pos = position;
                    policy.motion.speed = 0.0;
                    policy.physics.gravity = 0.0;
                    policy.pin_entrance_plane = false;
                    let (guid, _) = room.bots.add_stage_npc(&slot, catalog, &policy)
                        .map_err(|error| {
                            eprintln!("lobby boss spawn failed room={room_id}: {error}");
                            IdentityError::Protocol
                        })?;
                    room.bots.enable_first_stage_aim(guid);
                    guid
                }
                ChallengeKind::Spar => {
                    let report = room.bots.reconcile_infinite_with_changes(
                        1, 2, &template, catalog, &policy,
                    ).map_err(|error| {
                        eprintln!("lobby spar spawn failed room={room_id}: {error}");
                        IdentityError::Protocol
                    })?;
                    *report.added.first().ok_or(IdentityError::Protocol)?
                }
            };
            if room.geometry.is_none()
                && let Some(profile) = self.scene_ground.profile((room.scene_id() & 0xff) as u16)
                && matches!(kind, ChallengeKind::Spar)
            {
                room.bots.snap_ground(profile);
                room.bots.pin_ground(profile);
            }
            self.lobby_challenges.rooms.get_mut(&room_id)
                .ok_or(IdentityError::WrongPhase)?.enemy = Some(enemy);
        }
        let mut frames = room.bots.entry_frames(catalog).map_err(|_| IdentityError::Protocol)?;
        frames.extend(room.bots.initial_physics_frames());
        frames.push(Self::combat_string_frame(kind.objective())?.body);
        Ok(frames)
    }

    /// Call after the normal robot/combat tick. Both results are based on
    /// authoritative core deaths, not on client-side reports of victory.
    pub(super) fn tick_lobby_challenges(&mut self, now: Instant) -> Result<(), IdentityError> {
        self.lobby_challenges.pending.retain(|ticket, _| {
            self.game_sessions.get(ticket).and_then(Option::as_ref).is_some_and(|game| {
                matches!(game.lobby_room_return, Some(LobbyRoomReturn::Match(MATCH_TYPE)))
            })
        });
        self.lobby_challenges.rooms.retain(|id, _| self.rooms.get(*id).is_some());
        let room_ids = self.lobby_challenges.rooms.keys().copied().collect::<Vec<_>>();
        for room_id in room_ids {
            let Some(challenge) = self.lobby_challenges.rooms.get(&room_id) else { continue };
            let ticket = challenge.ticket;
            let kind = challenge.kind;
            let player = challenge.player;
            let enemy = challenge.enemy;
            let ready_since = challenge.ready_since;
            let self_destructed = challenge.self_destructed;
            let return_at = challenge.return_at;
            if let Some(return_at) = return_at {
                if now < return_at { continue; }
                let Some(mut game) = self.game_sessions.get_mut(&ticket).and_then(Option::take) else {
                    continue;
                };
                let result = if game.phase == Phase::GameConnected && game.arena == Some(room_id) {
                    self.game_lobby_challenge_scene_leave(&mut game, &[])
                } else {
                    Ok(Vec::new())
                };
                if let Some(slot) = self.game_sessions.get_mut(&ticket) { *slot = Some(game); }
                self.deliver_frames(ticket, result?)?;
                continue;
            }
            let connected = self.game_sessions.get(&ticket).and_then(Option::as_ref)
                .is_some_and(|game| game.phase == Phase::GameConnected
                    && game.arena == Some(room_id) && game.disconnected_at.is_none()
                    && game.outbox.is_some());
            let member = self.rooms.get(room_id)
                .and_then(|room| room.members.get(&ticket));
            let player_ready = connected && member.is_some_and(|member| {
                member.player.id.get() as u64 == player
                    && member.entered && !member.dismantled
                    && member.participation == crate::arena::Participation::Combat
                    && member.last_relayed_physics_frame.is_some()
                    && core_alive(&member.health)
            });
            let Some(enemy) = enemy else {
                if !player_ready {
                    if let Some(challenge) = self.lobby_challenges.rooms.get_mut(&room_id) {
                        challenge.ready_since = None;
                    }
                    continue;
                }
                let Some(started) = ready_since else {
                    self.lobby_challenges.rooms.get_mut(&room_id)
                        .ok_or(IdentityError::WrongPhase)?.ready_since = Some(now);
                    self.deliver_frames(ticket, vec![Self::combat_string_frame(
                        "战车已就绪，10 秒后对手入场。",
                    )?])?;
                    continue;
                };
                if now.saturating_duration_since(started) < PREPARE_TIME {
                    continue;
                }
                match self.spawn_lobby_challenge_enemy(room_id) {
                    Ok(frames) => {
                        if let Some(member) = self.rooms.get_mut(room_id)
                            .and_then(|room| room.members.get_mut(&ticket))
                        {
                            member.protected_until = Some(now + SPAWN_PROTECTION);
                        }
                        self.deliver(ticket, frames)?;
                        self.deliver_frames(ticket, vec![Self::combat_string_frame(
                            "对手已入场，战车有 5 秒保护时间。",
                        )?])?;
                    }
                    Err(error) => {
                        eprintln!("lobby challenge spawn failed room={room_id}: {error}");
                        self.lobby_challenges.rooms.get_mut(&room_id)
                            .ok_or(IdentityError::WrongPhase)?.return_at = Some(now + RETURN_DELAY);
                        self.deliver_frames(ticket, vec![Self::combat_string_frame(
                            "对手生成失败，即将返回联机大厅。",
                        )?])?;
                    }
                }
                continue;
            };
            if !connected {
                if let Some(member) = self.rooms.get_mut(room_id)
                    .and_then(|room| room.members.get_mut(&ticket))
                {
                    member.protected_until = Some(now + PREPARE_TIME);
                }
                continue;
            }
            let Some(room) = self.rooms.get(room_id) else { continue };
            let Some(member) = room.members.get(&ticket) else { continue };
            let Some(enemy_health) = room.bots.health(enemy) else { continue };
            let lost = self_destructed || !core_alive(&member.health);
            let won = !core_alive(enemy_health);
            if !won && !lost { continue; }
            if let Some(room) = self.rooms.get_mut(room_id) {
                room.bots.mark_dead(enemy);
                if let Some(member) = room.members.get_mut(&ticket) {
                    member.protected_until = Some(now + RETURN_DELAY);
                }
            }
            let frame = Self::combat_string_frame(kind.result(won && !lost))?;
            self.deliver_frames(ticket, vec![frame])?;
            if let Some(challenge) = self.lobby_challenges.rooms.get_mut(&room_id) {
                challenge.return_at = Some(now + RETURN_DELAY);
            }
        }
        Ok(())
    }
}
