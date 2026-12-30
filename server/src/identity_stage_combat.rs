//! Armed module trials with a sequence of attributed NPC kills.
//!
//! Task ids, counts, NPC ids and tank templates come from the recovered
//! info_task/info_npc/info_tank_conf rows. Spawn poses and stationary bot
//! control are private reconstruction choices because no original dynamic
//! spawn trace is available.

use super::{GameSession, IdentityCore, IdentityError};
use crate::arena::RoomId;
use crate::trial::StageKillTask;

impl IdentityCore {
    pub(super) fn tick_stage_clocks(&mut self, now_ms: u64) -> Result<(), IdentityError> {
        let mut deliveries = Vec::new();
        for (&ticket, session) in &mut self.game_sessions {
            let Some(game) = session.as_mut() else { continue };
            let (Some(trial), Some(room_id)) = (&mut game.trial, game.arena) else { continue };
            if trial.combat_expired(now_ms) {
                let room = self.rooms.get_mut(room_id).ok_or(IdentityError::WrongPhase)?;
                // A confirmed kill may be waiting for its completion write.
                if !room.wave_credits.is_empty() {
                    continue;
                }
                let mut frames = room.bots.clear();
                frames.extend(trial.defeat_combat_stage());
                deliveries.push((ticket, frames));
            } else if let Some(frame) = trial.pending_timer(now_ms) {
                deliveries.push((ticket, vec![frame]));
            }
        }
        for (ticket, frames) in deliveries {
            self.deliver(ticket, frames)?;
        }
        Ok(())
    }

    pub(super) fn spawn_current_stage_kill_target(
        &mut self,
        game: &GameSession,
    ) -> Result<(u64, Vec<Vec<u8>>), IdentityError> {
        let (target, kills) = game
            .trial
            .as_ref()
            .and_then(|trial| trial.kill_stage_current())
            .ok_or(IdentityError::Protocol)?;
        self.spawn_stage_kill_target(game, target, kills)
    }

    fn spawn_stage_kill_target(
        &mut self,
        game: &GameSession,
        target: StageKillTask,
        ordinal: u32,
    ) -> Result<(u64, Vec<Vec<u8>>), IdentityError> {
        let stage = game
            .trial
            .as_ref()
            .ok_or(IdentityError::WrongPhase)?
            .stage();
        let pos = stage_target_pose(stage, target.task, ordinal).ok_or(IdentityError::Protocol)?;
        // Private range layout. Present the drill tank at an angle and the
        // shield wall front-on, rather than firing down its full width.
        let yaw = match (stage, target.task) {
            (1180, 310) => std::f32::consts::FRAC_PI_4,
            (1180, 320) => std::f32::consts::FRAC_PI_2,
            _ => 0.0,
        };
        let (sin, cos) = (yaw * 0.5).sin_cos();
        self.spawn_trial_target_with_tank(
            game,
            target.npc_id,
            target.tank_tpl,
            pos,
            false,
            [0.0, sin, 0.0, cos],
        )
    }

    /// Consume one room-confirmed death for the active kill objective. The
    /// credit stays queued when persistence fails so the next room tick retries.
    pub(super) fn settle_stage_combat_credit(
        &mut self,
        room_id: RoomId,
    ) -> Result<(), IdentityError> {
        loop {
            let Some(&(victim, player_guid)) = self
                .rooms
                .get(room_id)
                .and_then(|room| room.wave_credits.first())
            else {
                return Ok(());
            };
            let Some(ticket) = self.rooms.get(room_id).and_then(|room| {
                room.members.iter().find_map(|(ticket, member)| {
                    (member.player.id.get() as u64 == player_guid).then_some(*ticket)
                })
            }) else {
                if let Some(room) = self.rooms.get_mut(room_id) {
                    room.wave_credits.remove(0);
                }
                continue;
            };
            let Some(mut game) = self.game_sessions.get_mut(&ticket).and_then(Option::take) else {
                if let Some(room) = self.rooms.get_mut(room_id) {
                    room.wave_credits.remove(0);
                }
                continue;
            };
            let result = (|| -> Result<Vec<Vec<u8>>, IdentityError> {
                if game.arena != Some(room_id) || game.player.get() as u64 != player_guid {
                    return Ok(Vec::new());
                }
                let Some(trial) = game.trial.as_ref() else {
                    return Ok(Vec::new());
                };
                let stage = trial.stage();
                if !crate::trial::is_kill_stage(stage) {
                    return Ok(Vec::new());
                }
                let Some((task, target_guid, kills)) = trial.kill_stage_target() else {
                    return Ok(Vec::new());
                };
                if target_guid != victim {
                    return Ok(Vec::new());
                }
                let room = self.rooms.get(room_id).ok_or(IdentityError::WrongPhase)?;
                if room.bots.entry(victim).map(|entry| entry.npc_id)
                    != Some(u64::from(task.npc_id))
                    || !room
                        .bots
                        .actor(victim)
                        .is_some_and(|actor| !actor.is_alive())
                {
                    return Ok(Vec::new());
                }
                let next_kills = kills + 1;
                let task_done = next_kills >= task.count;
                let next_task = if task_done {
                    crate::trial::next_kill_task(stage, task.task)
                } else {
                    Some(task)
                };
                let (next_guid, spawn_frames, first_pass) = if let Some(next) = next_task {
                    let ordinal = if task_done { 0 } else { next_kills };
                    let (guid, frames) = self.spawn_stage_kill_target(&game, next, ordinal)?;
                    (Some(guid), frames, None)
                } else {
                    let first = self
                        .store
                        .record_stage_completion(
                            game.player,
                            &crate::stages::StageRecord {
                                stage_id: stage,
                                category: crate::stages::TUTORIAL_STAGE_STAR,
                                stars: 1,
                            },
                        )
                        .map_err(IdentityError::Store)?;
                    (None, Vec::new(), Some(first))
                };
                let progress = game
                    .trial
                    .as_mut()
                    .ok_or(IdentityError::WrongPhase)?
                    .advance_kill_stage(victim, next_guid, first_pass);
                let room = self
                    .rooms
                    .get_mut(room_id)
                    .ok_or(IdentityError::WrongPhase)?;
                let mut frames = progress;
                frames.extend(room.bots.remove(victim));
                frames.extend(spawn_frames);
                Ok(frames)
            })();
            let slot = self
                .game_sessions
                .get_mut(&ticket)
                .ok_or(IdentityError::WrongPhase)?;
            *slot = Some(game);
            let frames = result?;
            if let Some(room) = self.rooms.get_mut(room_id) {
                room.wave_credits.remove(0);
            }
            if !frames.is_empty() {
                self.deliver(ticket, frames)?;
            }
        }
    }
}

fn stage_target_pose(stage: u32, task: u32, ordinal: u32) -> Option<[f32; 3]> {
    // Private placements on the highest exported scene surface at each
    // horizontal point. Y is that surface plus half the vertical extent of
    // the recovered blueprint below its origin.
    match (stage, task) {
        (1050, 130) => Some([-1600.0, 2.3, -400.0]),
        (1050, 140) => Some([-1600.0, 1.0, -380.0]),
        (1070, 170) => Some(match ordinal % 5 {
            0 => [-1700.0, 51.7, 760.0],
            1 => [-1640.0, 49.9, 790.0],
            2 => [-1760.0, 49.9, 790.0],
            3 => [-1660.0, 51.0, 840.0],
            _ => [-1740.0, 51.0, 840.0],
        }),
        (1090, 190) => Some(match ordinal % 2 {
            0 => [-1680.0, -5.7, -600.0],
            _ => [-1680.0, -5.7, -560.0],
        }),
        (1120, 230) => Some([-940.0, 6.9, -1900.0]),
        (1120, 240) => Some([-940.0, 6.9, -1880.0]),
        (1130, 260) => Some([-1710.0, 62.0, 1150.0]),
        (1180, 310) => Some([260.0, 42.9, -32.0]),
        (1180, 320) => Some([240.0, 53.1, -32.0]),
        (1180, 330) => Some([260.0, 42.9, -32.0]),
        // Leave room for the guided missile's initial vertical boost before
        // steering down to the lower platform (exported surface y = 59.3).
        (1210, 360) => Some([-1890.0, 64.3, -1000.0]),
        (1210, 370) => Some([-1890.0, 64.3, -950.0]),
        (1210, 380) => Some([-1890.0, 64.3, -900.0]),
        _ => None,
    }
}
