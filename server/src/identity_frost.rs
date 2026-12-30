//! Room target selection for the admitted 3411010 frost skill.
//!
//! The 0.6 s client state comes from `info_buff`. The native motion states
//! are projected onto individual modules, never the entire tank. This private
//! server chooses a 35-unit sphere around the equipped block, matching the
//! short-range distance already used by the firegun. All visible, eligible
//! enemy vehicles within it receive the native state; no speed or damage is
//! imposed. Scene mesh and known builder shapes block sight. Other vehicle
//! bodies and unknown builder shapes are not modelled as occluders here.
//! Existing Parry-backed line queries are reused without new dependencies:
//! <https://github.com/dimforge/parry/blob/master/crates/parry3d/examples/solid_ray_cast3d.rs>.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use super::{
    IdentityCore, IdentityError, RoomBuffKey, RoomBuffOrigin, RoomCombatBuffs,
    identity_gravity_gun, unix_millis,
};
use crate::arena::combat::{CombatCatalog, EquipmentControl, bomb_plane_flight, grid_position_key};
use crate::arena::volley::block_world_position;
use crate::arena::{ArenaRoom, MemberId, Participation, RoomId};
use crate::arena_geometry::ArenaGeometry;
use crate::arena_infinite::ArenaPhase;
use crate::arena_skills::{self, PlacedKind, PlacedSkills};
use crate::combat_skill_effects::{self, BuffEffect, EffectEventKind, Reapply, SkillFamily};
use crate::combat_skill_runtime::{RoomSkillParticipant, room_participants};
use crate::combat_status::TeamScope;

const FROST_TYPE: u32 = 3_411_010;

// 34110100 follows the offline field implementation. The two tracker links
// are private mappings to the corresponding addbuff actions, not captures.
fn motion_type(parent: u32) -> Option<u32> {
    match parent {
        4120 => Some(41200),
        4121 => Some(41210),
        FROST_TYPE => Some(34_110_100),
        _ => None,
    }
}

fn motion_blocks(room: &ArenaRoom, catalog: &CombatCatalog, target: u64) -> BTreeSet<u64> {
    room.members.values().find(|m| m.player.id.get() as u64 == target)
        .map(|m| &m.health).or_else(|| room.bots.health(target))
        .into_iter().flat_map(|health| health.values())
        .filter(|b| b.hp > 0 && catalog.frost_motion_affected(b.block_type))
        .map(|b| b.block_guid).collect()
}

impl RoomCombatBuffs {
    fn frost_motion(&mut self, room: &ArenaRoom, catalog: &CombatCatalog,
        event: &combat_skill_effects::EffectEvent, frames: &mut Vec<Vec<u8>>) {
        use crate::combat_status::{encode_buff_add, encode_buff_del, encode_buff_refresh};
        let Some(child) = motion_type(event.type_id) else { return };
        let key = RoomBuffKey { target: event.target, type_id: event.type_id, skin_type: event.skin_type };
        let live = motion_blocks(room, catalog, event.target);
        let previous = self.frost_recipients.entry(key).or_default();
        for &id in previous.difference(&live) {
            frames.push(encode_buff_del(id, child, event.skin_type));
        }
        for &id in &live {
            frames.push(if previous.contains(&id) {
                encode_buff_refresh(id, child, event.remaining)
            } else {
                encode_buff_add(id, child, event.skin_type)
            });
        }
        *previous = live;
    }

    pub(super) fn frost_snapshot(&self, room: &ArenaRoom, catalog: &CombatCatalog) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for (key, recipients) in &self.frost_recipients {
            let Some(child) = motion_type(key.type_id) else { continue };
            for &id in recipients.intersection(&motion_blocks(room, catalog, key.target)) {
                frames.push(crate::combat_status::encode_buff_add(id, child, key.skin_type));
            }
        }
        frames
    }

    // All skills can advance the shared room clock, including smoke and healing.
    pub(super) fn finish_effects(&mut self, events: impl IntoIterator<Item = combat_skill_effects::EffectEvent>)
        -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for event in events {
            frames.push(event.frame());
            if matches!(event.kind, EffectEventKind::Removed | EffectEventKind::Expired) {
                let key = RoomBuffKey { target: event.target, type_id: event.type_id, skin_type: event.skin_type };
                self.origins.remove(&key);
                if let Some(child) = motion_type(event.type_id)
                    && let Some(blocks) = self.frost_recipients.remove(&key)
                {
                    frames.extend(blocks.into_iter().map(|id|
                        crate::combat_status::encode_buff_del(id, child, event.skin_type)));
                }
            }
        }
        frames
    }
}
const PRIVATE_RADIUS: f32 = 35.0;

pub(crate) fn manages(block_type: u32, weapon_type: u32) -> bool {
    block_type == FROST_TYPE && weapon_type == FROST_TYPE
}

struct FrostCast {
    source: u64,
    targets: Vec<RoomSkillParticipant>,
}

fn prepare(
    room: &ArenaRoom,
    catalog: &CombatCatalog,
    ticket: MemberId,
    block_guid: u64,
    geometry: &ArenaGeometry,
    placements: Option<&PlacedSkills>,
    now: Instant,
    online: impl Fn(MemberId) -> bool,
) -> Option<FrostCast> {
    let member = room.members.get(&ticket)?;
    let source = member.player.id.get() as u64;
    if !member.entered
        || member.dismantled
        || member.participation != Participation::Combat
        || !bomb_plane_flight::alive(room, source)
        || room
            .infinite
            .as_ref()
            .is_some_and(|rules| rules.phase() == ArenaPhase::Ended)
        || room.has_spec_perm_at(source, crate::combat_status::COMBAT_SPEC_INVISIBLE, now)
        || !member
            .snapshot
            .pos
            .iter()
            .chain(member.snapshot.rotation.iter())
            .all(|value| value.is_finite())
    {
        return None;
    }
    let block = member
        .plan
        .plan
        .iter()
        .find(|block| block.id == block_guid)?;
    let weapon = catalog.weapon(
        crate::blueprints::garage_mode(member.plan.id),
        block,
        EquipmentControl::Player,
    )?;
    if !manages(block.block_type, weapon.weapon_type_id)
        || weapon.config.component() != Some("skill_emp")
        || weapon.config.skill_type.as_deref() != Some("skill_frost")
    {
        return None;
    }
    let hash = grid_position_key(<[i16; 3]>::try_from(block.position.as_slice()).ok()?);
    if !member
        .health
        .get(&hash)
        .is_some_and(|health| health.block_guid == block_guid && health.hp > 0)
    {
        return None;
    }
    let origin = block_world_position(member.snapshot, hash);
    if !origin.iter().all(|value| value.is_finite()) {
        return None;
    }

    let mut builders = BTreeMap::new();
    if let Some(party) = &room.party_build {
        for block in party.iter() {
            builders.insert(block.guid, (block.block_type, block.coord, block.rotation));
        }
    }
    if let Some(placements) = placements {
        for item in placements.iter() {
            if let PlacedKind::BuildBlock { block_type } = item.kind {
                builders.insert(item.guid, (block_type, item.pos, item.rot));
            }
        }
    }
    let targets = room_participants(room)
        .into_iter()
        .filter(|target| {
            if !target.alive
                || target.guid == source
                || !target.position.iter().all(|axis| axis.is_finite())
                || room.has_spec_perm_at(
                    target.guid,
                    crate::combat_status::COMBAT_SPEC_INVISIBLE,
                    now,
                )
                || !bomb_plane_flight::hostile(room, source, target.guid, target.bot, now)
            {
                return false;
            }
            let valid = if target.bot {
                !room.bots.is_protected(target.guid)
                    && room
                        .bots
                        .health(target.guid)
                        .is_some_and(|health| health.values().any(|block| block.hp > 0))
            } else {
                room.members
                    .iter()
                    .find(|(_, member)| member.player.id.get() as u64 == target.guid)
                    .is_some_and(|(&ticket, member)| {
                        online(ticket)
                            && !member.protected_until.is_some_and(|until| now < until)
                            && member.health.values().any(|block| block.hp > 0)
                    })
            };
            let distance_squared = (0..3)
                .map(|axis| (target.position[axis] - origin[axis]).powi(2))
                .sum::<f32>();
            valid
                && distance_squared.is_finite()
                && distance_squared <= PRIVATE_RADIUS.powi(2)
                && geometry.line_of_sight(origin, target.position) == Some(true)
                && !crate::arena_builder_visibility::builder_blocks_line(
                    room.map_scene_id(),
                    origin,
                    target.position,
                    builders.values().copied(),
                )
        })
        .map(|mut target| {
            target.team = Some(arena_skills::team_of(room, target.guid));
            target
        })
        .collect();
    Some(FrostCast { source, targets })
}

impl IdentityCore {
    /// Read the admitted emitter's contact branch. World overlaps, ultimate
    /// shields and the 1004121 overlap-only variant have no direct addbuff.
    pub(super) fn apply_tracker_impact(
        &mut self,
        room_id: RoomId,
        source: crate::arena_infinite::DamageSource,
        hit: &mut crate::arena::HitOutcome,
        now: f64,
    ) -> Result<(), IdentityError> {
        let weapon = match source.weapon_type {
            1_004_120 => 4120,
            4122 => 4_004_122,
            id if crate::arena::volley::tracker::is_tracker_weapon(id) => id,
            _ => return Ok(()),
        };
        if crate::arena::combat::is_ult_shield_block(hit.block_type) {
            return Ok(());
        }
        let actions = &self.config.combat.actions;
        let emitter = actions.get(&format!("emit_{weapon}"));
        let Some(branch) = emitter.and_then(|row| {
            if hit.shield.is_some() {
                row.get("shield_actions")
            } else {
                row.get("action")?.get("0")
            }
        }).and_then(|list| list.as_array()) else {
            return Ok(());
        };
        let effects: Vec<_> = branch.iter().filter_map(|name| {
            let action = actions.get(name.as_str()?)?;
            if action.get("template")?.as_str()? != "addbuff" {
                return None;
            }
            let id = u32::try_from(action.get("buff_type")?.as_u64()?).ok()?;
            combat_skill_effects::official_buff_row(id)
        }).collect();
        if effects.is_empty() {
            return Ok(());
        }
        let state = self.combat_buffs.entry(room_id).or_insert_with(|| RoomCombatBuffs::new(now));
        let elapsed = (now - state.last_tick).max(0.0) as f32;
        state.last_tick = now;
        if elapsed > 0.0 {
            self.advance_combat_buffs(room_id, elapsed)?;
        }
        let room = self.rooms.get(room_id).ok_or(IdentityError::WrongPhase)?;
        let participants = room_participants(room);
        let live = |guid| {
            let mut actor = participants.iter().find(|p| p.guid == guid && p.alive).copied()?;
            actor.team = Some(arena_skills::team_of(room, guid));
            Some(actor)
        };
        let (Some(owner), Some(target)) = (live(source.player_id), live(hit.target)) else {
            return Ok(());
        };
        let state = self.combat_buffs.get_mut(&room_id).ok_or(IdentityError::WrongPhase)?;
        let mut frames = Vec::new();
        let mut motion = Vec::new();
        for row in effects {
            let effect = BuffEffect {
                family: SkillFamily::TrackerImpact,
                type_id: row.type_id,
                duration: row.last_time,
                spec_perm: row.spec_perm,
                skin_type: 0,
                // Friendly-fire and immunity were checked by hit settlement.
                team_scope: Some(TeamScope::Any),
            };
            if let Some(event) = state.runtime
                .apply_participant_effect(&owner, &target, &effect, Reapply::Refresh)
                .map_err(|_| IdentityError::Protocol)?
            {
                frames.push(event.frame());
                state.frost_motion(room, &self.config.combat, &event, &mut motion);
            }
        }
        frames.extend(motion);
        // Carry both messages with the accepted hit so a detached reporter
        // receives the same frames as observers, before the HP update.
        hit.broadcast.splice(0..0, frames);
        Ok(())
    }

    /// Call only for the same block's successful Game3041/Game1047 pair.
    /// Return frames for the current requester and the normal peer broadcast.
    /// Existing timers are advanced here without sending to the temporarily
    /// detached requester's session from inside the handler.
    pub(super) fn apply_frost(
        &mut self,
        room_id: RoomId,
        ticket: MemberId,
        block: u64,
        now: Instant,
    ) -> Result<Vec<Vec<u8>>, IdentityError> {
        let Some(room) = self.rooms.get(room_id) else {
            return Ok(Vec::new());
        };
        let geometry = room.geometry.as_deref().unwrap_or(&self.arena_geometry);
        let Some(cast) = prepare(
            room,
            &self.config.combat,
            ticket,
            block,
            geometry,
            self.skill_placements.get(&room_id),
            now,
            |target_ticket| {
                identity_gravity_gun::session_can_control(
                    self.game_sessions
                        .get(&target_ticket)
                        .and_then(Option::as_ref),
                    room_id,
                )
            },
        ) else {
            return Ok(Vec::new());
        };
        if cast.targets.is_empty() {
            return Ok(Vec::new());
        }
        let Some(row) = combat_skill_effects::official_buff_row(FROST_TYPE) else {
            eprintln!("frost info_buff row is unavailable in room {room_id}");
            return Ok(Vec::new());
        };
        let buff = BuffEffect {
            family: SkillFamily::Frost,
            type_id: row.type_id,
            duration: row.last_time,
            spec_perm: row.spec_perm,
            // No buff-specific skin variant is established.
            skin_type: 0,
            team_scope: Some(TeamScope::Any),
        };
        let mut source = room_participants(room)
            .into_iter()
            .find(|participant| participant.guid == cast.source)
            .ok_or(IdentityError::WrongPhase)?;
        source.team = Some(arena_skills::team_of(room, source.guid));
        let clock = unix_millis()? as f64 / 1000.0;
        let state = self
            .combat_buffs
            .entry(room_id)
            .or_insert_with(|| RoomCombatBuffs::new(clock));
        let elapsed = (clock - state.last_tick).max(0.0) as f32;
        state.last_tick = clock;
        let events = state
            .runtime
            .tick_room(room, elapsed)
            .map_err(|_| IdentityError::Protocol)?;
        let mut frames = state.finish_effects(events);
        for target in cast.targets {
            match state
                .runtime
                .apply_participant_effect(&source, &target, &buff, Reapply::Refresh)
            {
                Ok(Some(event)) => {
                    state.origins.insert(
                        RoomBuffKey {
                            target: target.guid,
                            type_id: buff.type_id,
                            skin_type: buff.skin_type,
                        },
                        RoomBuffOrigin {
                            source: cast.source,
                            block_guid: block,
                        },
                    );
                    frames.push(event.frame());
                    state.frost_motion(room, &self.config.combat, &event, &mut frames);
                }
                Ok(None) => {}
                Err(error) => eprintln!(
                    "frost status rejected in room {room_id} for target {}: {error}",
                    target.guid
                ),
            }
        }
        self.sync_room_spec_perms(room_id);
        Ok(frames)
    }
}
