//! Room scheduling and entry replay for 3604020 bombardment.
//!
//! The domain module documents the private prediction tolerances and the
//! 1.7-second effect-window interpretation. No HP, shield damage, radius or
//! native landing behavior is inferred by this room adapter.

use std::collections::BTreeMap;
use std::time::Instant;

use super::{IdentityCore, IdentityError, frames_contain_block, placed_state_frame, unix_millis};
use crate::arena::combat::{
    CombatCatalog, CombatOutput, CombatRequest, EquipmentControl,
    bombardment::{self, BombardmentError, BombardmentProjectile},
};
use crate::arena::volley::munition_tanks;
use crate::arena::{ArenaRoom, HitOutcome, MemberId, Participation, RoomId};
use crate::arena_geometry::ArenaGeometry;
use crate::arena_infinite::{ArenaFrame, ArenaPhase, DamageSource};
use crate::arena_messages::{self, EmitterDestroyReason};
use crate::arena_skills::PlacedSkills;
use crate::munitions::SweepTarget;

/// 2023-08-17 player table row 15 publishes 150 outer / 300 inner module and
/// 75 / 150 core for 3604020. A contact on the tank body sits inside the inner
/// ring; the ring radii themselves are not recovered, so no area expansion is
/// attempted and only the directly contacted tank is settled.
const TANK_DAMAGE_ACTION: &[u8] = b"damage_3604020_2";

pub(crate) fn manages(block_type: u32, weapon_type: u32) -> bool {
    bombardment::manages(block_type, weapon_type)
}

#[derive(Debug)]
pub(crate) enum BombardmentLaunchError {
    WrongRequest,
    InvalidOwner,
    WrongEquipment,
    Domain(BombardmentError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BombardmentCommitError {
    DifferentScene,
}

pub(crate) struct BombardmentPrepared {
    scene_id: u64,
    projectile: BombardmentProjectile,
    frames: [Vec<u8>; 2],
}

struct ActiveProjectile {
    projectile: BombardmentProjectile,
    create_frame: Vec<u8>,
}

struct RoomBombardment {
    scene_id: u64,
    active: Vec<ActiveProjectile>,
}

#[derive(Default)]
pub(crate) struct BombardmentSchedule {
    rooms: BTreeMap<RoomId, RoomBombardment>,
}

/// Prepare without changing the room, cooldown, or outgoing messages.
/// The same authenticated session must later submit this prepared result.
pub(crate) fn prepare(
    room: &ArenaRoom,
    catalog: &CombatCatalog,
    ticket: MemberId,
    request: &CombatRequest,
    fallback_geometry: &ArenaGeometry,
    placements: Option<&PlacedSkills>,
    now: Instant,
) -> Result<BombardmentPrepared, BombardmentLaunchError> {
    let CombatRequest::Skill {
        tank_guid,
        block_guid,
        ..
    } = request
    else {
        return Err(BombardmentLaunchError::WrongRequest);
    };
    let member = room
        .members
        .get(&ticket)
        .ok_or(BombardmentLaunchError::InvalidOwner)?;
    if member.player.id.get() as u64 != *tank_guid
        || !member.entered
        || member.dismantled
        || member.participation != Participation::Combat
    {
        return Err(BombardmentLaunchError::InvalidOwner);
    }
    let block = member
        .plan
        .plan
        .iter()
        .find(|block| block.id == *block_guid)
        .ok_or(BombardmentLaunchError::WrongEquipment)?;
    if !member
        .health
        .values()
        .any(|health| health.block_guid == block.id && health.hp > 0)
    {
        return Err(BombardmentLaunchError::WrongEquipment);
    }
    let weapon = catalog
        .weapon(
            crate::blueprints::garage_mode(member.plan.id),
            block,
            EquipmentControl::Player,
        )
        .filter(|weapon| manages(block.block_type, weapon.weapon_type_id))
        .ok_or(BombardmentLaunchError::WrongEquipment)?;
    let geometry = room.geometry.as_deref().unwrap_or(fallback_geometry);
    let (projectile, frames) = bombardment::prepare(
        catalog, room, member, block, &weapon, request, geometry, placements, now,
    )
    .map_err(BombardmentLaunchError::Domain)?;
    Ok(BombardmentPrepared {
        scene_id: room.scene_id(),
        projectile,
        frames,
    })
}

impl BombardmentSchedule {
    pub(crate) fn discard_room(&mut self, room_id: RoomId) {
        self.rooms.remove(&room_id);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rooms.is_empty()
    }

    /// Commit exactly once and append the 1042/110 pair only if the ordinary
    /// skill pipeline returned this source block's Game1047 success.
    pub(crate) fn commit(
        &mut self,
        room_id: RoomId,
        prepared: BombardmentPrepared,
        output: &mut CombatOutput,
    ) -> Result<bool, BombardmentCommitError> {
        if !frames_contain_block(&output.owner, 1047, prepared.projectile.emitter.block) {
            return Ok(false);
        }
        if self
            .rooms
            .get(&room_id)
            .is_some_and(|room| room.scene_id != prepared.scene_id)
        {
            return Err(BombardmentCommitError::DifferentScene);
        }
        let room = self
            .rooms
            .entry(room_id)
            .or_insert_with(|| RoomBombardment {
                scene_id: prepared.scene_id,
                active: Vec::new(),
            });
        room.active.push(ActiveProjectile {
            create_frame: prepared.frames[0].clone(),
            projectile: prepared.projectile,
        });
        output.owner.extend(prepared.frames.iter().cloned());
        output.observers.extend(prepared.frames);
        Ok(true)
    }

    /// Send to a new observer only, after its source tank exists. Each live
    /// emitter has one original create frame followed by its current pose.
    pub(crate) fn entry_frames(&self, room_id: RoomId, scene_id: u64) -> Vec<Vec<u8>> {
        let Some(room) = self
            .rooms
            .get(&room_id)
            .filter(|room| room.scene_id == scene_id)
        else {
            return Vec::new();
        };
        room.active
            .iter()
            .flat_map(|shot| {
                [
                    shot.create_frame.clone(),
                    arena_messages::physics_full(
                        shot.projectile.emitter.guid,
                        &shot.projectile.emitter.pose,
                    ),
                ]
            })
            .collect()
    }
}

fn settle_tank_contact(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    projectile: &BombardmentProjectile,
    target: SweepTarget,
    now: Instant,
) -> Option<HitOutcome> {
    let hash = u32::try_from(target.block).ok()?;
    let member = room
        .members
        .iter()
        .find(|(_, member)| member.player.id.get() as u64 == target.player)
        .map(|(&ticket, _)| ticket);
    let robot = member.is_none();
    let attacker = projectile.emitter.owner;
    if !crate::arena::combat::bomb_plane_flight::hostile(
        room,
        attacker,
        target.player,
        robot,
        now,
    ) || room.bots.is_protected(target.player)
        || member.is_some_and(|ticket| {
            room.members[&ticket]
                .protected_until
                .is_some_and(|until| now < until)
        })
    {
        return None;
    }
    let damage = catalog
        .action_damage(TANK_DAMAGE_ACTION)
        .map(|row| row.damage_vs_module)?;
    let break_core = !room
        .infinite
        .as_ref()
        .is_some_and(|rules| rules.phase() == ArenaPhase::Running);
    let outcome = match member {
        Some(ticket) => room.resolve_member_hit(
            ticket,
            hash,
            damage,
            TANK_DAMAGE_ACTION,
            attacker,
            projectile.emitter.pose.pos,
            break_core,
            catalog,
        ),
        None => room.resolve_bot_hit_from(
            attacker,
            target.player,
            hash,
            damage,
            TANK_DAMAGE_ACTION,
            break_core,
            catalog,
        ),
    }?;
    room.reveal_after_damage(target.player);
    Some(outcome)
}

fn settle_impact(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    projectile: &BombardmentProjectile,
    impact: bombardment::BombardmentImpact,
    now: Instant,
    hits: &mut Vec<(HitOutcome, u64)>,
    building_hits: &mut Vec<(u64, u16)>,
) {
    match impact.contact {
        bombardment::BombardmentContact::Tank(target) => {
            if let Some(outcome) = settle_tank_contact(room, catalog, projectile, target, now) {
                hits.push((outcome, projectile.emitter.owner));
            }
        }
        bombardment::BombardmentContact::Builder(guid) => {
            if let Some(damage) = catalog
                .action_damage(TANK_DAMAGE_ACTION)
                .and_then(|row| row.damage_vs_building)
            {
                building_hits.push((guid, damage));
            }
        }
        bombardment::BombardmentContact::Scene => {}
    }
}

impl IdentityCore {
    /// The caller temporarily takes the schedule out of IdentityCore. All
    /// entered observers receive each pose and terminal frame once.
    pub(super) fn tick_room_bombardments(
        &mut self,
        schedule: &mut BombardmentSchedule,
        now: Instant,
    ) -> Result<(), IdentityError> {
        let rooms: Vec<_> = schedule.rooms.keys().copied().collect();
        let mut first_error = None;
        for room_id in rooms {
            let Some(mut state) = schedule.rooms.remove(&room_id) else {
                continue;
            };
            let allowed = self.held_weapons_allowed(room_id);
            let Some(room) = self.rooms.get_mut(room_id) else {
                continue;
            };
            if room.scene_id() != state.scene_id {
                continue;
            }
            let running = allowed
                && room.accepting_entrants
                && !room
                    .infinite
                    .as_ref()
                    .is_some_and(|rules| rules.phase() == ArenaPhase::Ended);
            let geometry = room
                .geometry
                .clone()
                .unwrap_or_else(|| self.arena_geometry.clone());
            let tanks = if running {
                munition_tanks(room)
            } else {
                Vec::new()
            };
            let placements = self.skill_placements.get(&room_id);
            let mut frames = Vec::new();
            let mut retained = Vec::new();
            let mut hits = Vec::new();
            let mut building_hits = Vec::new();
            for mut shot in state.active {
                let guid = shot.projectile.emitter.guid;
                let weapon = shot.projectile.emitter.weapon_type;
                let tick = if running {
                    shot.projectile
                        .advance(room, &geometry, placements, &tanks, now)
                } else {
                    match shot.projectile.cancel() {
                        Some(event) => match shot.projectile.event_frames(event) {
                            Ok(bodies) => frames.extend(
                                bodies.into_iter().map(|body| ArenaFrame { to: None, body }),
                            ),
                            Err(error) => {
                                eprintln!("bombardment {guid} cancellation frame failed: {error}");
                                frames.push(ArenaFrame {
                                    to: None,
                                    body: arena_messages::delete_emitter(
                                        guid,
                                        weapon,
                                        EmitterDestroyReason::Removed,
                                    ),
                                });
                                first_error.get_or_insert(IdentityError::Protocol);
                            }
                        },
                        None => {}
                    }
                    continue;
                };
                match tick {
                    Ok(tick) => {
                        frames.push(ArenaFrame {
                            to: None,
                            body: arena_messages::physics_full(guid, &tick.pose),
                        });
                        let mut encoding_failed = false;
                        let mut settled_impact = false;
                        for event in tick.events {
                            match event {
                                bombardment::BombardmentEvent::Immobilised(impact) => {
                                    settle_impact(
                                        room,
                                        &self.config.combat,
                                        &shot.projectile,
                                        impact,
                                        now,
                                        &mut hits,
                                        &mut building_hits,
                                    );
                                    settled_impact = true;
                                }
                                bombardment::BombardmentEvent::Ended(
                                    bombardment::BombardmentEnd::Impact(impact),
                                ) if !settled_impact => {
                                    settle_impact(
                                        room,
                                        &self.config.combat,
                                        &shot.projectile,
                                        impact,
                                        now,
                                        &mut hits,
                                        &mut building_hits,
                                    );
                                    settled_impact = true;
                                }
                                _ => {}
                            }
                            match shot.projectile.event_frames(event) {
                                Ok(bodies) => frames.extend(
                                    bodies.into_iter().map(|body| ArenaFrame { to: None, body }),
                                ),
                                Err(error) => {
                                    eprintln!("bombardment {guid} event frame failed: {error}");
                                    let _ = shot.projectile.cancel();
                                    frames.push(ArenaFrame {
                                        to: None,
                                        body: arena_messages::delete_emitter(
                                            guid,
                                            weapon,
                                            EmitterDestroyReason::Removed,
                                        ),
                                    });
                                    first_error.get_or_insert(IdentityError::Protocol);
                                    encoding_failed = true;
                                    break;
                                }
                            }
                        }
                        if !tick.finished && !encoding_failed {
                            retained.push(shot);
                        }
                    }
                    Err(BombardmentError::NonMonotonicTime) => {
                        eprintln!("bombardment {guid} has non-monotonic room time");
                        first_error.get_or_insert(IdentityError::Protocol);
                        retained.push(shot);
                    }
                    Err(error) => {
                        eprintln!("bombardment {guid} stopped: {error:?}");
                        let _ = shot.projectile.cancel();
                        frames.push(ArenaFrame {
                            to: None,
                            body: arena_messages::delete_emitter(
                                guid,
                                weapon,
                                EmitterDestroyReason::Removed,
                            ),
                        });
                        first_error.get_or_insert(IdentityError::Protocol);
                    }
                }
            }
            state.active = retained;
            let (_, deliveries) = Self::split_arena_frames(room, frames, None);
            if !state.active.is_empty() {
                schedule.rooms.insert(room_id, state);
            }
            for (ticket, messages) in deliveries {
                if let Err(error) = self.deliver(ticket, messages) {
                    if first_error.is_none() {
                        first_error = Some(error);
                    } else {
                        eprintln!("bombardment delivery failed: {error}");
                    }
                }
            }
            for (guid, damage) in building_hits {
                let Some(hit) = self
                    .skill_placements
                    .get_mut(&room_id)
                    .and_then(|placed| placed.hit(guid, damage))
                else {
                    continue;
                };
                let frame = if hit.after_hp <= 0.0 {
                    if let Some(room) = self.rooms.get_mut(room_id) {
                        room.remove_party_block_guid(guid);
                    }
                    Some(hit.item.destroy_frame())
                } else {
                    placed_state_frame(&hit)
                };
                if let Some(frame) = frame
                    && let Err(error) = self.broadcast_room(room_id, frame, None)
                    && first_error.is_none()
                {
                    first_error = Some(error);
                }
            }
            for (outcome, attacker) in hits {
                let at = unix_millis()? as f64 / 1000.0;
                let tick = self.room_hit_tick(
                    room_id,
                    outcome,
                    DamageSource::shot_by(attacker, 3_604_020),
                    at,
                )?;
                self.apply_arena_tick(room_id, None, tick)?;
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}
