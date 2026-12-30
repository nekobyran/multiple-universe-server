//! Native repeated ray actions during an accepted held skill.

use std::time::{Duration, Instant};

use super::{IdentityCore, IdentityError};
use crate::arena::{ArenaMember, Participation};
use crate::arena::combat::hand_gun::HeldRayPulse;
use crate::arena::combat::{ActionRecord, CombatCatalog, EquipmentControl, grid_position_key, raycast};
use crate::arena_infinite::ArenaPhase;
use crate::trial_messages::BlueprintBlock;

// The archived 4040 bursts have a 0.1 s median interval. Other Gatling rows
// use that same private-server cadence until their own timing is recovered.
const INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const SHOT_INTERVAL: f32 = 0.1;

#[derive(Clone)]
pub(crate) struct HeldGatling {
    next: Instant,
    aggregate: Option<bool>,
}

impl HeldGatling {
    pub(crate) fn new(now: Instant, prepare_seconds: f32, aggregate: Option<bool>) -> Self {
        Self {
            next: now + Duration::from_secs_f32(prepare_seconds),
            aggregate,
        }
    }

    fn take_due(&mut self, now: Instant) -> Option<Option<bool>> {
        if now < self.next {
            return None;
        }
        let following = self.next + INTERVAL;
        self.next = if following > now { following } else { now + INTERVAL };
        Some(self.aggregate)
    }
}

/// The 4040 archive contains `barrel_idx` in data when the client uses its
/// local socket. Rows with `use_server_rot_pos` also need the current 3040 pose.
fn action_frame(
    catalog: &CombatCatalog,
    member: &ArenaMember,
    block: &BlueprintBlock,
    aggregate: Option<bool>,
    now: Instant,
) -> Result<Option<(Vec<Vec<u8>>, Option<HeldRayPulse>)>, u32> {
    let garage = crate::blueprints::garage_mode(member.plan.id);
    let Some(weapon) = catalog.weapon(garage, block, EquipmentControl::Player) else {
        return Err(block.block_type);
    };
    let ray = weapon.config.held_ray_emitter(weapon.weapon_type_id)
        .ok_or(weapon.weapon_type_id)?;
    let name = format!("raycast_emit_{ray}");
    let row = catalog.actions.get(&name).ok_or(weapon.weapon_type_id)?;
    if row.get("template").and_then(serde_json::Value::as_str) != Some("raycast_emit")
        || row.get("client_perform").and_then(serde_json::Value::as_u64) != Some(1)
    {
        return Err(weapon.weapon_type_id);
    }
    let Some(barrel) = member.barrels.get(&block.id) else {
        return Ok(None);
    };
    let index = if barrel.selected == -1 && barrel.positions.len() == 1 {
        0
    } else if let Ok(index) = usize::try_from(barrel.selected) {
        index
    } else {
        return Ok(None);
    };
    let (Some(&origin), Some(&raw)) = (barrel.positions.get(index), barrel.directions.get(index)) else {
        return Ok(None);
    };
    let length = raw.iter().map(|axis| axis * axis).sum::<f32>().sqrt();
    if !length.is_finite() || length == 0.0 {
        return Ok(None);
    }
    let direction = raw.map(|axis| axis / length);
    let grid = <[i16; 3]>::try_from(block.position.as_slice()).map_err(|_| weapon.weapon_type_id)?;
    let hash = grid_position_key(grid);
    let block_pos = crate::arena::volley::block_world_position(member.snapshot, hash);
    let skin = crate::arena_skills::block_skin_type(&member.plan, block.id);
    let mut extra = vec![
        ("barrel_idx".into(), (index as u32).into()),
        ("block_type".into(), block.block_type.into()),
        ("pos".into(), raycast::vector(block_pos)),
        ("weapon_type".into(), weapon.weapon_type_id.into()),
        ("shoot_dir".into(), raycast::vector(direction)),
        ("weapon_hash".into(), hash.into()),
        ("weapon_pos".into(), raycast::vector(block_pos)),
        ("skin_type".into(), skin.into()),
    ];
    if let Some(aggregate) = aggregate {
        extra.push(("button_aggregate".into(), aggregate.into()));
    }
    let mut data = vec![("barrel_idx".into(), (index as u32).into())];
    if row.get("use_server_rot_pos").and_then(serde_json::Value::as_u64) == Some(1) {
        data.push(("pos".into(), raycast::vector(origin)));
        data.push(("dir".into(), raycast::vector(direction)));
    }
    let session = raycast::session();
    let action = ActionRecord {
        action_type: name.as_bytes().to_vec(),
        attacker: member.player.id.get() as u64,
        block_guid: block.id,
        emit_guid: 0,
        target: 0,
        session,
        extra_args: raycast::pack(extra),
        data: raycast::pack(data),
    };
    let mut frames = vec![
        crate::arena_messages::combat_action(&action)
            .map_err(|_| weapon.weapon_type_id)?,
    ];
    frames.extend(catalog.player_recoil_records_for_action(
        &weapon,
        member.player.id.get() as u64,
        block,
        &member.plan,
        member.snapshot,
        barrel,
        session,
        aggregate,
        Some(&name),
    ));
    // A single damage name may be used by both a projectile and a ray.
    // Bind only the direct action of the actual emitted ray to this pulse.
    let pulse = if matches!(weapon.config.weapon_component.as_deref(),
        Some("weapon_hand_gun" | "weapon_gatlin"))
    {
        let damage_id = row.get("action").and_then(|hits| hits.get("0"))
            .and_then(serde_json::Value::as_array)
            .and_then(|items| items.iter().find_map(|item| {
                item.as_str()?.strip_prefix("damage_")?.parse::<u32>().ok()
            }))
            .ok_or(weapon.weapon_type_id)?;
        let ray_range = crate::arena::combat::charge_ray_hit::raycast_world_distance(catalog, &name)
            .ok_or(weapon.weapon_type_id)?;
        let range = super::skill_scene_range(weapon.config.max_distance)
            .map_or(ray_range, |skill| skill.min(ray_range));
        Some(HeldRayPulse {
            session, skill: weapon.weapon_type_id, damage_id, range,
            origin, direction, fired: now,
        })
    } else {
        None
    };
    Ok(Some((frames, pulse)))
}

impl IdentityCore {
    pub(super) fn tick_room_gatlings(&mut self, now: Instant) -> Result<(), IdentityError> {
        let mut actions = Vec::new();
        let sessions = &self.game_sessions;
        for room_id in self.rooms.ids() {
            if !self.held_weapons_allowed(room_id) {
                continue;
            }
            let Some(room) = self.rooms.get_mut(room_id) else {
                continue;
            };
            if room.infinite.as_ref().is_some_and(|rules| rules.phase() == ArenaPhase::Ended) {
                continue;
            }
            let view = &*room;
            let candidates: Vec<_> = view.members.iter().flat_map(|(ticket, member)| {
                let owner = member.player.id.get() as u64;
                let connected = sessions.get(ticket).and_then(Option::as_ref)
                    .is_some_and(|game| game.arena == Some(room_id)
                        && !game.leaving_arena && game.disconnected_at.is_none());
                let active = connected && member.entered && !member.dismantled
                    && member.participation == Participation::Combat
                    && view.combat_alive.get(&owner) != Some(&false)
                    && !view.has_spec_perm_at(owner, crate::combat_status::COMBAT_SPEC_INVISIBLE, now)
                    && !view.infinite.as_ref().and_then(|rules| rules.competitor(owner))
                        .is_some_and(|entry| !entry.alive);
                member.skills.iter().filter_map(move |(block, state)| {
                    (active && state.has_active_ray()
                        && member.health.values().any(|cell| cell.block_guid == *block && cell.hp > 0)
                        && !view.emp_silence.is_silenced(owner, *block, now))
                        .then_some((*ticket, *block))
                })
            }).collect();
            for (ticket, block_guid) in candidates {
                let Some(aggregate) = room.members.get_mut(&ticket)
                    .and_then(|member| member.skills.get_mut(&block_guid))
                    .and_then(|state| state.gatling.as_mut())
                    .and_then(|held| held.take_due(now))
                else {
                    continue;
                };
                let member = &room.members[&ticket];
                let Some(block) = member.plan.plan.iter().find(|block| block.id == block_guid) else {
                    continue;
                };
                match action_frame(&self.config.combat, member, block, aggregate, now) {
                    Ok(Some((frames, emitted))) => {
                        if self.native_physics_qa.is_some_and(|qa| qa.player == member.player.id) {
                            super::identity_native_physics_qa::held_ray(block.block_type, block.id);
                        }
                        let pulse = (block.block_type == 4040 && room.match_type() == 800
                            && room.map_scene_id() == 112).then_some((ticket, block_guid));
                        if let Some(shot) = emitted
                            && let Some(state) = room.members.get_mut(&ticket)
                                .and_then(|member| member.skills.get_mut(&block_guid))
                        {
                            state.held_pulses.emit(shot);
                        }
                        for (index, body) in frames.into_iter().enumerate() {
                            actions.push((room_id, body, if index == 0 { pulse } else { None }));
                        }
                    }
                    Ok(None) => {}
                    Err(weapon) => {
                        eprintln!("gatling action unavailable for weapon {weapon} in room {room_id}");
                        if let Some(state) = room.members.get_mut(&ticket)
                            .and_then(|member| member.skills.get_mut(&block_guid))
                        {
                            state.gatling = None;
                        }
                    }
                }
            }
        }
        for (room_id, body, pulse) in actions {
            self.broadcast_room(room_id, body, None)?;
            if let Some((ticket, block)) = pulse {
                self.resolve_factory_pulse(room_id, ticket, block)?;
            }
        }
        Ok(())
    }
}
