//! Normal 3404010 only. Flight and placed effects have independent identities.
use super::*;
use crate::arena::volley::{grenade_targets, munition_tanks};
use crate::{fields, wire};
use std::collections::BTreeSet;

// 56 untouched effects in decoded-public-search burst 25 s after Game510.
// The trigger and damage curves are compatibility values, not stock HP rows.
// The local reference uses 7 * 3 for proximity and 80 * scale for damage.
// Chained explosions bridge gaps up to 37.39; a 38.87 gap stayed separate.
const PROXIMITY: f32 = 21.0;
const REACH: f32 = 38.0;
const LIFETIME: Duration = Duration::from_secs(25);

pub(crate) struct EnergyArea {
    pub(crate) id: u64,
    pub(crate) owner: u64,
    block: u64,
    hash: u32,
    skin: u32,
    pub(crate) position: Vec3,
    force: f32,
    deadline: Instant,
}

impl EnergyArea {
    pub(crate) fn new(room: &ArenaRoom, shot: &EmpProjectile, now: Instant) -> Self {
        let owner = shot.emitter.owner;
        let block = shot.emitter.block;
        let hash = room.members.values().find(|m| m.player.id.get() as u64 == owner)
            .map(|m| &m.health).or_else(|| room.bots.health(owner))
            .and_then(|hp| hp.iter().find(|(_, h)| h.block_guid == block))
            .map_or(0, |(&hash, _)| hash);
        Self {
            id: crate::world::next_entity_guid(), owner, block, hash, skin: shot.emitter.skin,
            position: shot.emitter.pose.pos, force: shot.force, deadline: now + LIFETIME,
        }
    }

    pub(crate) fn start(&self) -> Vec<u8> {
        let mut body = wire::encode_message_id(388).expect("native effect id");
        body.extend(fields::encode_string(b"340401003").expect("fixed effect"));
        body.extend(fields::encode_u64(self.id));
        body.extend(fields::encode_vector3(self.position));
        body.extend(fields::encode_u64(self.owner));
        body.extend(fields::encode_u32(self.skin));
        body
    }

    pub(crate) fn stop(&self) -> Vec<u8> {
        let mut body = wire::encode_message_id(389).expect("native effect removal");
        body.extend(fields::encode_u64(self.id));
        body
    }

    pub(crate) fn burst(&self, room: &mut ArenaRoom, catalog: &CombatCatalog, now: Instant)
        -> Result<EmpEffects, EmpEffectError>
    {
        let point = raycast::vector(self.position);
        let action = ActionRecord {
            action_type: b"sfx_340401004".to_vec(),
            attacker: self.owner,
            block_guid: self.block,
            emit_guid: 0,
            target: 0,
            session: raycast::session(),
            extra_args: raycast::pack(vec![
                ("weapon_type".into(), WEAPON.into()), ("weapon_hash".into(), self.hash.into()),
                ("pos".into(), point.clone()), ("skin_type".into(), self.skin.into()),
            ]),
            data: raycast::pack(vec![
                ("pos".into(), point), ("dir".into(), raycast::vector([0.0, 1.0, 0.0])),
                ("skin_type".into(), self.skin.into()),
            ]),
        };
        let body = arena_messages::combat_action(&action).map_err(EmpEffectError::Frame)?;
        let mut effects = EmpEffects { frames: vec![ArenaFrame { to: None, body }], hits: Vec::new() };
        overlap(room, catalog, &mut effects, self.owner, self.position, None, self.force, 3.0, now)?;
        Ok(effects)
    }
}

/// Calibrate against volleys at 0.232, 0.631 and 0.762 s. The last volley
/// has two named hits and an untargeted burst, not three proven direct hits.
/// Delayed blasts left 1200 HP after a pair and 300 in a separate volley.
pub(crate) fn damage_buildings(
    room: &mut ArenaRoom, placed: &mut crate::arena_skills::PlacedSkills,
    cells: &[CombatCell], point: Vec3, owner: u64, direct: Option<(u64, f32)>,
    frames: &mut Vec<ArenaFrame>,
) {
    let origin = Vector::from_array(point.map(f64::from));
    for cell in cells {
        if !cell.damageable || !super::super::hitscan::targetable_enemy(room, owner, cell.owner) {
            continue;
        }
        let damage = match direct {
            Some((guid, growth)) if guid == cell.guid => (450.0 + 600.0 * growth).round() as u16,
            _ => {
                let reach = f64::from(REACH * direct.map_or(1.0, |(_, g)| (1.0 + 2.0 * g) / 3.0));
                if (cell.pose.translation - origin).length() > reach + cell.bound
                    || cell.shape.distance_to_point(&cell.pose, origin, true) > reach
                {
                    continue;
                }
                900
            }
        };
        let Some(hit) = placed.hit(cell.guid, damage) else { continue };
        let body = if hit.after_hp <= 0.0 {
            room.remove_party_block_guid(cell.guid);
            hit.item.destroy_frame()
        } else {
            let key = hit.item.block_hash.expect("combat cell carries a native grid key");
            arena_messages::sync_build_block_hp(u64::from(key), hit.after_hp.round() as u32)
        };
        frames.push(ArenaFrame { to: None, body });
    }
}

fn eligible(room: &ArenaRoom, owner: u64, target: u64, now: Instant) -> bool {
    let robot = room.bots.actor(target).is_some();
    if !hostile(room, owner, target, robot, now) {
        return false;
    }
    if robot {
        return !room.bots.is_protected(target);
    }
    room.player_damage_allowed(owner, target) && room.members.values()
        .find(|m| m.player.id.get() as u64 == target)
        .is_some_and(|m| m.protected_until.is_none_or(|until| now >= until))
}

pub(crate) fn take_triggered(
    room: &mut ArenaRoom, now: Instant, impacts: &[Vec3],
) -> Vec<EnergyArea> {
    if room.energy_areas.is_empty() {
        return Vec::new();
    }
    let tanks = munition_tanks(room);
    let mut pending = Vec::new();
    let mut fired = Vec::new();
    let mut fronts = impacts.to_vec();
    for area in std::mem::take(&mut room.energy_areas) {
        if now >= area.deadline || tanks.iter().any(|tank| {
            eligible(room, area.owner, tank.player, now)
                && tank.nearest_block_distance(area.position).is_some_and(|(_, d)| d <= PROXIMITY)
        }) {
            fronts.push(area.position);
            fired.push(area);
        } else {
            pending.push(area);
        }
    }
    while let Some(center) = fronts.pop() {
        let mut index = 0;
        while index < pending.len() {
            let distance2 = (0..3).map(|i| (pending[index].position[i] - center[i]).powi(2)).sum::<f32>();
            if distance2 <= REACH * REACH {
                let area = pending.swap_remove(index);
                fronts.push(area.position);
                fired.push(area);
            } else {
                index += 1;
            }
        }
    }
    room.energy_areas = pending;
    fired
}

#[allow(clippy::too_many_arguments)]
pub(super) fn overlap(
    room: &mut ArenaRoom, catalog: &CombatCatalog, effects: &mut EmpEffects, owner: u64,
    point: Vec3, direct: Option<(u64, u32)>, force: f32, scale: f32, now: Instant,
) -> Result<(), EmpEffectError> {
    let mut targets = Vec::new();
    if let Some(hit) = direct {
        targets.push((hit, DAMAGE_ACTION));
    }
    let action: &[u8] = if scale >= 3.0 { b"damage_3404010" } else { b"damage_3404010_0" };
    for hit in grenade_targets(room, owner, point, REACH * scale / 3.0, direct) {
        targets.push(((hit.target, hit.block_hash), action));
    }
    let break_core = !room.infinite.as_ref().is_some_and(|r| r.phase() == ArenaPhase::Running);
    let damage = catalog.weapon_damage(WEAPON).map_or_else(
        || (80.0 * scale).round() as u16, |row| row.damage_vs_module,
    );
    let mut pushed = BTreeSet::new();
    for ((target, block_hash), name) in targets {
        if !eligible(room, owner, target, now) { continue; }
        let Some(kind) = room.block_type_of(target, block_hash) else { continue };
        if (super::super::is_shield_block(kind) || super::super::is_ult_shield_block(kind))
            && !room.generator_exposed(target, block_hash, kind)
        {
            continue;
        }
        let member = room.members.iter().find(|(_, m)| m.player.id.get() as u64 == target)
            .map(|(&ticket, _)| ticket);
        let hit = super::super::hitscan::HitTarget { target, block_hash };
        let Some(outcome) = room.resolve_physical_hit(
            member, hit, damage, name, owner, point, break_core, catalog,
        ) else { continue };
        effects.hits.push(CombatHit { outcome, attacker: owner, weapon_type: WEAPON });
        room.reveal_after_damage_at(target, now);
        if force > 0.0 && pushed.insert(target) {
            let world = [0.0, force, 0.0];
            if let Some(ticket) = member {
                let Some(local) = vehicle_local_vector(room.members[&ticket].snapshot.rotation, world) else {
                    eprintln!("energy burst ignored invalid force rotation for target {target}");
                    continue;
                };
                let id = room.next_force_id;
                let Some(next) = id.checked_add(1) else {
                    eprintln!("energy burst cannot reserve another force id");
                    continue;
                };
                room.next_force_id = next;
                effects.frames.push(ArenaFrame {
                    to: Some(target),
                    body: arena_messages::add_server_continuous_force(id, local, [0.0; 3], 0, 1),
                });
            } else if room.bots.can_receive_magnet_force(target)
                && !room.bots.queue_magnet_force(target, world)
            {
                eprintln!("energy burst could not move bot {target}");
            }
        }
    }
    Ok(())
}
