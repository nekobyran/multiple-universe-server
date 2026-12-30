//! Room delivery and terminal ordering for 3404010 emitters.

use std::collections::VecDeque;
use std::time::Instant;

use super::{IdentityCore, IdentityError, identity_magnet, unix_millis};
use crate::arena::RoomId;
use crate::arena::combat::{
    CombatHit,
    emp_trap::{self, EmpEnd, EmpProjectile, area::EnergyArea},
};
use crate::arena::volley::{grenade::projectile_cells, munition_tanks};
use crate::arena_infinite::{ArenaFrame, ArenaPhase, DamageSource};
use crate::arena_messages::{self, EmitterDestroyReason};

struct EmpDelivery {
    before_hit: Vec<ArenaFrame>,
    hits: Vec<CombatHit>,
    delete: Option<Vec<u8>>,
}

impl IdentityCore {
    /// Each projectile is settled completely before advancing the next one,
    /// so an earlier core break updates the room before the next collision.
    pub(super) fn tick_room_emp_traps(&mut self, now: Instant) -> Result<(), IdentityError> {
        for room_id in self.rooms.ids() {
            let allowed = self.held_weapons_allowed(room_id);
            let Some(room) = self.rooms.get_mut(room_id) else {
                continue;
            };
            if room.emp_projectiles.is_empty() && room.energy_areas.is_empty() {
                continue;
            }
            if allowed {
                identity_magnet::refresh_fixed_combat_teams(room, self.mode_matches.get(&room_id));
            }
            let mut impacts = Vec::new();
            let mut pending: VecDeque<_> = std::mem::take(&mut room.emp_projectiles).into();
            while let Some(projectile) = pending.pop_front() {
                if let Err(error) = self.tick_emp_projectile(room_id, projectile, now, &mut impacts) {
                    if let Some(room) = self.rooms.get_mut(room_id) {
                        room.emp_projectiles.extend(pending);
                    }
                    return Err(error);
                }
            }
            self.tick_energy_areas(room_id, now, allowed, &impacts)?;
        }
        Ok(())
    }

    fn tick_energy_areas(
        &mut self, room_id: RoomId, now: Instant, allowed: bool, impacts: &[[f32; 3]],
    ) -> Result<(), IdentityError> {
        let Some(room) = self.rooms.get_mut(room_id) else { return Ok(()) };
        if room.energy_areas.is_empty() {
            return Ok(());
        }
        let active = allowed && room.accepting_entrants
            && !room.infinite.as_ref().is_some_and(|r| r.phase() == ArenaPhase::Ended);
        let mut cancelled = Vec::new();
        room.energy_areas.retain(|area| {
            let keep = active && (room.bots.actor(area.owner).is_some()
                || room.members.values().any(|m| m.player.id.get() as u64 == area.owner));
            if !keep {
                cancelled.push(ArenaFrame { to: None, body: area.stop() });
            }
            keep
        });
        let triggered = emp_trap::area::take_triggered(room, now, impacts);
        let mut error = self.deliver_emp_frames(room_id, cancelled).err();
        for area in triggered {
            let Some(room) = self.rooms.get_mut(room_id) else { break };
            let delivery = match area.burst(room, &self.config.combat, now) {
                Ok(mut effects) => {
                    if let Some(placed) = self.skill_placements.get_mut(&room_id) {
                        let cells = projectile_cells(room, Some(placed));
                        emp_trap::area::damage_buildings(room, placed, &cells, area.position,
                            area.owner, None, &mut effects.frames);
                    }
                    EmpDelivery {
                        before_hit: effects.frames, hits: effects.hits, delete: Some(area.stop()),
                    }
                }
                Err(issue) => {
                    eprintln!("energy area burst failed: {issue:?}");
                    error.get_or_insert(IdentityError::Protocol);
                    EmpDelivery { before_hit: Vec::new(), hits: Vec::new(), delete: Some(area.stop()) }
                }
            };
            if let Err(issue) = self.finish_emp(room_id, area.id, delivery) {
                error.get_or_insert(issue);
            }
        }
        error.map_or(Ok(()), Err)
    }

    fn tick_emp_projectile(
        &mut self,
        room_id: RoomId,
        mut projectile: EmpProjectile,
        now: Instant,
        impacts: &mut Vec<[f32; 3]>,
    ) -> Result<(), IdentityError> {
        let allowed = self.held_weapons_allowed(room_id);
        let Some(room) = self.rooms.get_mut(room_id) else {
            return Ok(());
        };
        let running = allowed
            && room.accepting_entrants
            && !room
                .infinite
                .as_ref()
                .is_some_and(|rules| rules.phase() == ArenaPhase::Ended);
        let guid = projectile.emitter.guid;
        let weapon_type = projectile.emitter.weapon_type;
        let mut delivery = EmpDelivery {
            before_hit: Vec::new(),
            hits: Vec::new(),
            delete: None,
        };
        let mut keep = false;

        if running {
            let geometry = room
                .geometry
                .clone()
                .unwrap_or_else(|| self.arena_geometry.clone());
            let tanks = munition_tanks(room);
            let cells = if weapon_type == emp_trap::WEAPON {
                projectile_cells(room, self.skill_placements.get(&room_id))
            } else {
                Vec::new()
            };
            match projectile.advance_scene(&geometry, &tanks, &cells, now) {
                Ok(tick) => {
                    projectile.emitter.pose.frame_cnt =
                        projectile.emitter.pose.frame_cnt.wrapping_add(1);
                    // 110 carries the actual simulated pose even on the terminal tick.
                    delivery.before_hit.push(ArenaFrame {
                        to: None,
                        body: arena_messages::physics_full(guid, &projectile.emitter.pose),
                    });
                    match tick.end {
                        None => keep = true,
                        Some(end @ EmpEnd::Collision { target, .. }) => {
                            match projectile.impact(room, &self.config.combat, end, now) {
                                Ok(effects) => {
                                    delivery.before_hit.extend(effects.frames);
                                    delivery.hits = effects.hits;
                                    let building = target.filter(|t| t.block == 0);
                                    if weapon_type == emp_trap::WEAPON
                                        && (building.is_some() || delivery.hits.iter().any(|h| h.outcome.shield.is_none()))
                                    {
                                        impacts.push(tick.position);
                                        if let Some(placed) = self.skill_placements.get_mut(&room_id) {
                                            emp_trap::area::damage_buildings(room, placed, &cells,
                                                tick.position, projectile.emitter.owner,
                                                Some((building.map_or(0, |t| t.player), projectile.growth())),
                                                &mut delivery.before_hit);
                                        }
                                    }
                                }
                                Err(error) => eprintln!("emp trap {guid} impact failed: {error:?}"),
                            }
                            delivery.delete = Some(arena_messages::delete_emitter(
                                guid,
                                weapon_type,
                                EmitterDestroyReason::Hit,
                            ));
                        }
                        Some(EmpEnd::Expired { .. }) if weapon_type == emp_trap::WEAPON => {
                            let reason = if projectile.bounced {
                                EmitterDestroyReason::Hit
                            } else {
                                EmitterDestroyReason::SelfBomb
                            };
                            let area = EnergyArea::new(room, &projectile, projectile.last_tick);
                            delivery.before_hit.push(ArenaFrame {
                                to: None, body: arena_messages::delete_emitter(guid, weapon_type, reason),
                            });
                            delivery.before_hit.push(ArenaFrame { to: None, body: area.start() });
                            room.energy_areas.push(area);
                        }
                        Some(EmpEnd::Expired { .. } | EmpEnd::OutOfRange { .. }) => {
                            delivery.delete = Some(arena_messages::delete_emitter(
                                guid,
                                weapon_type,
                                EmitterDestroyReason::Removed,
                            ));
                        }
                    }
                }
                Err(issue) => {
                    eprintln!("emp trap {guid} flight ended: {issue:?}");
                    delivery.delete = Some(arena_messages::delete_emitter(
                        guid,
                        weapon_type,
                        EmitterDestroyReason::Removed,
                    ));
                }
            }
        } else {
            delivery.delete = Some(arena_messages::delete_emitter(
                guid,
                weapon_type,
                EmitterDestroyReason::Removed,
            ));
        }

        if keep {
            room.emp_projectiles.push(projectile);
        }
        self.finish_emp(room_id, guid, delivery)
    }

    fn finish_emp(
        &mut self, room_id: RoomId, guid: u64, delivery: EmpDelivery,
    ) -> Result<(), IdentityError> {
        // A disconnected recipient must not leave an already-applied shield
        // hit without its central settlement or prevent emitter cleanup.
        let mut error = self.deliver_emp_frames(room_id, delivery.before_hit).err();
        for hit in delivery.hits {
            let result = unix_millis()
                .and_then(|millis| {
                    self.room_hit_tick(
                        room_id,
                        hit.outcome,
                        DamageSource::shot_by(hit.attacker, hit.weapon_type),
                        millis as f64 / 1000.0,
                    )
                })
                .and_then(|tick| self.apply_arena_tick(room_id, None, tick).map(|_| ()));
            if let Err(issue) = result {
                if error.is_none() {
                    error = Some(issue);
                } else {
                    eprintln!("emp trap {guid} hit settlement failed: {issue}");
                }
            }
        }
        if let Some(body) = delivery.delete {
            if let Err(issue) =
                self.deliver_emp_frames(room_id, vec![ArenaFrame { to: None, body }])
            {
                if error.is_none() {
                    error = Some(issue);
                } else {
                    eprintln!("emp trap {guid} emitter deletion failed: {issue}");
                }
            }
        }
        error.map_or(Ok(()), Err)
    }

    fn deliver_emp_frames(
        &mut self,
        room_id: RoomId,
        frames: Vec<ArenaFrame>,
    ) -> Result<(), IdentityError> {
        if frames.is_empty() {
            return Ok(());
        }
        let Some(room) = self.rooms.get(room_id) else {
            return Ok(());
        };
        let (_, deliveries) = Self::split_arena_frames(room, frames, None);
        let mut error = None;
        for (ticket, messages) in deliveries {
            if let Err(issue) = self.deliver(ticket, messages) {
                if error.is_none() {
                    error = Some(issue);
                } else {
                    eprintln!("emp trap delivery failed: {issue}");
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}
