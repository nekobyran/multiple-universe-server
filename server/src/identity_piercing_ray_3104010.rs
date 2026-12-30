//! Room-side 3104010 charge and double-barrel ray reconstruction.
//!
//! The four stages share the same 0.5 s cooldown. The archive has 4,081
//! paired launches, each with barrels 0 and 1 and a single session. The LAN
//! reference traces each barrel. Hull values are private calibrations, kept
//! separate from the unambiguous shield attributes on the ray actions.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::arena::combat::{
    self, ActionRecord, CombatCatalog, CombatHit, CombatOutput, CombatRequest, EquipmentControl,
    EquippedWeapon,
};
use crate::arena::{ArenaMember, ArenaRoom, MemberId, Participation};
use crate::trial_messages::BlueprintBlock;

pub(crate) const WEAPON_TYPE: u32 = 3_104_010;
const PRE_AIM: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reject {
    WrongRequest,
    InvalidOwner,
    InvalidEquipment,
    MissingAim,
    InvalidBarrel,
    InvalidCatalog,
    Stale,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Aim {
    scene: u64,
    started: Instant,
    consumed: bool,
}

type AimKey = (MemberId, u64);

#[derive(Default)]
pub(crate) struct PiercingRayAims {
    aims: BTreeMap<AimKey, Aim>,
}

/// Prepared before the ordinary 3041 gate and committed only after its 1047.
pub(crate) struct PreparedRay {
    key: AimKey,
    aim: Aim,
    attacker: u64,
    block: u64,
    barrels: [Option<BarrelRay>; 2],
    distance: f32,
    damage: u16,
    ray_action: String,
    hull_action: String,
    frames: [Vec<u8>; 2],
}

pub(crate) fn manages(block_type: u32, weapon_type: u32) -> bool {
    (block_type, weapon_type) == (WEAPON_TYPE, WEAPON_TYPE)
}

pub(crate) fn manages_action(action: &[u8]) -> bool {
    action.starts_with(b"raycast_emit_3104010_") || action.starts_with(b"damage_3104010_")
}

fn equipment<'a>(
    room: &'a ArenaRoom,
    catalog: &CombatCatalog,
    ticket: MemberId,
    block_guid: u64,
) -> Result<(&'a ArenaMember, &'a BlueprintBlock, EquippedWeapon), Reject> {
    let member = room.members.get(&ticket).ok_or(Reject::InvalidOwner)?;
    let owner = member.player.id.get() as u64;
    if !member.entered
        || member.dismantled
        || member.participation != Participation::Combat
        || room.combat_alive.get(&owner) == Some(&false)
        || room.has_spec_perm(owner, crate::combat_status::COMBAT_SPEC_INVISIBLE)
        || room.infinite.as_ref().is_some_and(|rules| {
            rules.phase() == crate::arena_infinite::ArenaPhase::Ended
                || rules.competitor(owner).is_some_and(|entry| !entry.alive)
        })
    {
        return Err(Reject::InvalidOwner);
    }
    let block = member
        .plan
        .plan
        .iter()
        .find(|block| block.id == block_guid && block.block_type == WEAPON_TYPE)
        .ok_or(Reject::InvalidEquipment)?;
    if !member
        .health
        .values()
        .any(|health| health.block_guid == block_guid && health.hp > 0)
    {
        return Err(Reject::InvalidEquipment);
    }
    let weapon = catalog
        .weapon(
            crate::blueprints::garage_mode(member.plan.id),
            block,
            EquipmentControl::Player,
        )
        .filter(|weapon| {
            manages(block.block_type, weapon.weapon_type_id)
                && weapon.config.component() == Some("skill_charge_connon")
                && weapon.config.weapon_component.as_deref() == Some("weapon_charge")
        })
        .ok_or(Reject::InvalidEquipment)?;
    Ok((member, block, weapon))
}

#[derive(Clone, Copy)]
struct BarrelRay {
    pos: [f32; 3],
    dir: [f32; 3],
}

impl PiercingRayAims {
    /// Call on the authenticated member's 1035. Repeated pre-aim updates do
    /// not restart the timer. Idle or another state clears the pending aim.
    pub(crate) fn observe_state(
        &mut self,
        room: &ArenaRoom,
        catalog: &CombatCatalog,
        ticket: MemberId,
        block: u64,
        state: u8,
        now: Instant,
    ) {
        let key = (ticket, block);
        if state != PRE_AIM || equipment(room, catalog, ticket, block).is_err() {
            self.aims.remove(&key);
            return;
        }
        let scene = room.scene_id();
        match self.aims.get(&key) {
            Some(aim) if aim.scene == scene => {}
            _ => {
                self.aims.insert(
                    key,
                    Aim {
                        scene,
                        started: now,
                        consumed: false,
                    },
                );
            }
        }
    }

    pub(crate) fn clear_member(&mut self, member: MemberId) {
        self.aims.retain(|(ticket, _), _| *ticket != member);
    }

    pub(crate) fn clear_block(&mut self, member: MemberId, block: u64) {
        self.aims.remove(&(member, block));
    }

    pub(crate) fn prepare(
        &self,
        room: &ArenaRoom,
        catalog: &CombatCatalog,
        ticket: MemberId,
        request: &CombatRequest,
        now: Instant,
    ) -> Result<PreparedRay, Reject> {
        let CombatRequest::Skill {
            tank_guid,
            block_guid,
            extra_kwargs,
        } = request
        else {
            return Err(Reject::WrongRequest);
        };
        let (member, block, weapon) = equipment(room, catalog, ticket, *block_guid)?;
        let attacker = member.player.id.get() as u64;
        if attacker != *tank_guid {
            return Err(Reject::InvalidOwner);
        }
        let key = (ticket, *block_guid);
        let aim = *self.aims.get(&key).ok_or(Reject::MissingAim)?;
        if aim.scene != room.scene_id() {
            return Err(Reject::Stale);
        }
        if aim.consumed {
            return Err(Reject::MissingAim);
        }

        let mut previous = 0.0_f32;
        let mut tier = 0_u8;
        let elapsed = now.saturating_duration_since(aim.started).as_secs_f32();
        for current in 1..=3 {
            let threshold = *weapon
                .config
                .charge_time
                .get(&current.to_string())
                .ok_or(Reject::InvalidCatalog)?;
            if !threshold.is_finite() || threshold <= previous {
                return Err(Reject::InvalidCatalog);
            }
            previous = threshold;
            if elapsed >= threshold {
                tier = current;
            }
        }
        let ray_action = format!("raycast_emit_{WEAPON_TYPE}_{tier}");
        let stage = weapon
            .config
            .start_action
            .get(tier.to_string())
            .and_then(serde_json::Value::as_array)
            .ok_or(Reject::InvalidCatalog)?;
        if stage
            .iter()
            .filter(|value| value.as_str() == Some(ray_action.as_str()))
            .count()
            != 2
        {
            return Err(Reject::InvalidCatalog);
        }
        let row = catalog
            .actions
            .get(&ray_action)
            .ok_or(Reject::InvalidCatalog)?;
        if row.get("template").and_then(serde_json::Value::as_str) != Some("raycast_emit")
            || row
                .get("client_perform")
                .and_then(serde_json::Value::as_u64)
                != Some(1)
        {
            return Err(Reject::InvalidCatalog);
        }
        let distance = combat::charge_ray_hit::raycast_world_distance(catalog, &ray_action)
            .ok_or(Reject::InvalidCatalog)?;
        let hull_action = row
            .get("action")
            .and_then(|action| action.get("0"))
            .and_then(serde_json::Value::as_array)
            .and_then(|actions| {
                actions
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .find(|action| action.starts_with("damage_"))
            })
            .filter(|action| catalog.actions.contains_key(*action))
            .ok_or(Reject::InvalidCatalog)?
            .to_owned();
        let damage = catalog.action_damage(hull_action.as_bytes())
            .map(|profile| profile.damage_vs_module)
            .ok_or(Reject::InvalidCatalog)?;
        let barrel = member
            .barrels
            .get(block_guid)
            .ok_or(Reject::InvalidBarrel)?;
        let grid = <[i16; 3]>::try_from(block.position.as_slice())
            .map_err(|_| Reject::InvalidEquipment)?;
        let block_hash = combat::grid_position_key(grid);
        let origin = room.target_block_center(attacker, block_hash).ok_or(Reject::InvalidBarrel)?;
        let socket = |index| {
            combat::skill_emitter::SkillEmitter::checked_barrel_pose(barrel, index, origin)
                .map(|(pos, dir)| BarrelRay { pos, dir })
                .ok_or(Reject::InvalidBarrel)
        };
        let first = socket(0)?;
        // Older single-socket senders still see the original action pair.
        // Do not invent a second physical hit from a missing socket.
        let second = (barrel.positions.len() > 1).then(|| socket(1)).transpose()?;
        let skin = crate::arena_skills::block_skin_type(&member.plan, *block_guid);
        let session = combat::raycast::session();
        let skill_id = combat::raycast::session();
        let mut frames = Vec::with_capacity(2);
        for (barrel_idx, BarrelRay { pos, dir }) in [first, second.unwrap_or(first)]
            .into_iter()
            .enumerate()
        {
            let mut extra = vec![
                ("barrel_idx".into(), (barrel_idx as u32).into()),
                ("block_type".into(), WEAPON_TYPE.into()),
                ("weapon_type".into(), WEAPON_TYPE.into()),
                ("weapon_hash".into(), block_hash.into()),
                ("skin_type".into(), skin.into()),
                ("skill_id".into(), skill_id.into()),
                ("pos".into(), combat::raycast::vector(origin)),
                ("weapon_pos".into(), combat::raycast::vector(origin)),
                ("shoot_dir".into(), combat::raycast::vector(dir)),
            ];
            if let Some(aggregate) = extra_kwargs
                .get("button_aggregate")
                .and_then(|v| v.as_bool())
            {
                extra.push(("button_aggregate".into(), aggregate.into()));
            }
            let action = ActionRecord {
                action_type: ray_action.as_bytes().to_vec(),
                attacker,
                block_guid: *block_guid,
                emit_guid: 0,
                target: 0,
                session,
                extra_args: combat::raycast::pack(extra),
                data: combat::raycast::pack(vec![
                    ("pos".into(), combat::raycast::vector(pos)),
                    ("dir".into(), combat::raycast::vector(dir)),
                    ("barrel_idx".into(), (barrel_idx as u32).into()),
                ]),
            };
            frames.push(
                crate::arena_messages::combat_action(&action)
                    .map_err(|_| Reject::InvalidCatalog)?,
            );
        }
        let frames: [Vec<u8>; 2] = frames.try_into().map_err(|_| Reject::InvalidCatalog)?;
        Ok(PreparedRay {
            key,
            aim,
            attacker,
            block: *block_guid,
            barrels: [Some(first), second],
            distance,
            damage,
            ray_action,
            hull_action,
            frames,
        })
    }

    /// A rejected generic skill never consumes this aim or produces a shot.
    /// Accepted casts consume it once for the whole pair.
    pub(crate) fn commit(
        &mut self,
        room: &mut ArenaRoom,
        catalog: &CombatCatalog,
        prepared: PreparedRay,
        output: &mut CombatOutput,
    ) -> Result<bool, Reject> {
        if !super::frames_contain_block(&output.owner, 1047, prepared.block) {
            return Ok(false);
        }
        if self.aims.get(&prepared.key) != Some(&prepared.aim)
            || room.scene_id() != prepared.aim.scene
        {
            return Err(Reject::Stale);
        }
        self.aims
            .get_mut(&prepared.key)
            .ok_or(Reject::Stale)?
            .consumed = true;
        output.owner.extend(prepared.frames.iter().cloned());
        // Release completes the input even when the ray hits no target.
        output.owner.push(combat::block_message(352, prepared.block));

        // Both rays see the same geometry. The first cannot open a hole for
        // the second in a module that existed at the instant of firing.
        let contacts = prepared.barrels.map(|ray| {
            let ray = ray?;
            let (hit, impact) = combat::hitscan::find_contact(
                room, prepared.attacker, ray.pos, ray.dir, prepared.distance,
            )?;
            Some((ray.pos, hit, impact))
        });
        prepared.settle_contacts(room, catalog, contacts, output);
        // The common skill gate queued 366. The 4,081 archived pairs all
        // deliver both rays and 367 before that success notification.
        output.observers.splice(0..0, prepared.frames.into_iter()
            .chain([combat::block_message(367, prepared.block)]));
        Ok(true)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContactKind {
    Direct,
    Shield,
    Neighbor,
}

impl PreparedRay {
    fn settle_contacts(
        &self,
        room: &mut ArenaRoom,
        catalog: &CombatCatalog,
        contacts: [Option<([f32; 3], combat::hitscan::HitTarget, [f32; 3])>; 2],
        output: &mut CombatOutput,
    ) {
        // Freeze both overlap sets before either barrel can detach a branch.
        let kinds = contacts.map(|contact| {
            if contact.is_some_and(|(_, hit, _)| room.piercer_intercepted(hit, false)) {
                ContactKind::Shield
            } else {
                ContactKind::Direct
            }
        });
        let nearby = std::array::from_fn::<_, 2, _>(|i| match contacts[i] {
            Some((_, target, impact)) if kinds[i] == ContactKind::Direct
                && matches!(self.hull_action.as_str(), "damage_3104010_4" | "damage_3104010_5") =>
                Self::neighbors(room, target, impact),
            _ => Vec::new(),
        });
        let mut accepted = [None; 2];
        for (index, contact) in contacts.iter().enumerate() {
            let Some((origin, target, _)) = *contact else { continue };
            // Notice 3090 counts 4/3/2/1 releases against one tier-one pool.
            // Both barrels may intersect it, but the shield debit is per cast.
            if kinds[index] == ContactKind::Shield && accepted[0] == Some(target) {
                continue;
            }
            if self.hit(room, catalog, origin, target, kinds[index], output)
                || accepted[0] == Some(target)
            {
                // A second simultaneous contact on the same plate still has
                // its own overlap even when the first destroyed the plate.
                accepted[index] = Some(target);
            }
        }
        for (index, contact) in contacts.into_iter().enumerate() {
            let Some((origin, _, _)) = contact else { continue };
            if accepted[index].is_none() {
                continue;
            }
            for &target in &nearby[index] {
                self.hit(room, catalog, origin, target, ContactKind::Neighbor, output);
            }
        }
    }

    pub(super) fn neighbors(
        room: &ArenaRoom,
        target: combat::hitscan::HitTarget,
        impact: [f32; 3],
    ) -> Vec<combat::hitscan::HitTarget> {
        use crate::arena::volley::{BLOCK_SIZE, quaternion_rotate};
        let (health, plan, snapshot, rotary) = if let Some((ticket, member)) = room.members.iter()
            .find(|(_, member)| member.player.id.get() as u64 == target.target)
        {
            (&member.health, &member.plan, member.snapshot, room.rotary.get(ticket))
        } else if let (Some(health), Some(actor)) = (room.bots.health(target.target), room.bots.actor(target.target)) {
            (health, actor.blueprint(), actor.snapshot(), None)
        } else {
            return Vec::new();
        };
        let Some(direct) = health.get(&target.block_hash) else { return Vec::new() };
        if direct.hp == 0 || combat::is_core(direct.block_type) {
            return Vec::new();
        }
        let [x, y, z, w] = snapshot.rotation;
        let local = quaternion_rotate([-x, -y, -z, w],
            std::array::from_fn(|i| (impact[i] - snapshot.pos[i]) / BLOCK_SIZE));
        let rotations: BTreeMap<_, _> = plan.plan.iter().map(|b| (b.id, b.rotation)).collect();
        let mut shapes = BTreeMap::new();
        for block in health.values() {
            let rotation = rotations.get(&block.block_guid).copied().unwrap_or(0);
            shapes.entry((block.block_type, rotation)).or_insert_with(|| {
                let template = crate::arena::rotary::physical_template(block.block_type);
                // Unknown modules use the same single-cell shape as the raycast.
                crate::arena::attachment::block_geometry(template, [0; 3], rotation)
                    .map(|geometry| geometry.cells)
                    .unwrap_or_else(|_| vec![[0; 3]])
            });
        }
        let cells = |hash, block: &combat::BlockHealth| {
            let grid = combat::decode_grid_position_key(hash);
            let pose = rotary.and_then(|state| state.local_pose(grid));
            let anchor = pose.map_or_else(|| grid.map(f32::from), |(pos, _)| pos);
            let rotation = rotations.get(&block.block_guid).copied().unwrap_or(0);
            shapes[&(block.block_type, rotation)].iter().map(move |cell| {
                let offset = cell.map(|v| v as f32);
                let rotated = pose.map_or(offset, |(_, delta)| quaternion_rotate(delta, offset));
                std::array::from_fn::<_, 3, _>(|i| anchor[i] + rotated[i])
            })
        };
        // Limit the overlap to the struck cell, not the full length of a gun.
        let distance = |p: &[f32; 3]| (0..3).map(|i| (p[i] - local[i]).powi(2)).sum::<f32>();
        let Some(center) = cells(target.block_hash, direct)
            .min_by(|a, b| distance(a).total_cmp(&distance(b))) else { return Vec::new() };
        health.iter().filter_map(|(&hash, block)| {
            if hash == target.block_hash || block.hp == 0 || combat::is_core(block.block_type) {
                return None;
            }
            let hit = combat::hitscan::HitTarget { block_hash: hash, ..target };
            let adjacent = cells(hash, block)
                .any(|p| (0..3).all(|i| (p[i] - center[i]).abs() <= 1.0));
            (adjacent && !(combat::is_ult_shield_block(block.block_type)
                && room.piercer_intercepted(hit, true))).then_some(hit)
        }).collect()
    }

    fn hit(
        &self,
        room: &mut ArenaRoom,
        catalog: &CombatCatalog,
        origin: [f32; 3],
        target: combat::hitscan::HitTarget,
        kind: ContactKind,
        output: &mut CombatOutput,
    ) -> bool {
        let target_ticket = room
            .members
            .iter()
            .find(|(_, member)| member.player.id.get() as u64 == target.target)
            .map(|(ticket, _)| *ticket);
        let Some(block) = target_ticket
            .and_then(|ticket| room.members.get(&ticket)?.health.get(&target.block_hash))
            .or_else(|| room.bots.health(target.target)?.get(&target.block_hash))
            .filter(|health| health.hp > 0)
        else {
            return false;
        };
        let generator = combat::is_shield_block(block.block_type)
            || combat::is_ult_shield_block(block.block_type);
        let action = match kind {
            ContactKind::Neighbor => "damage_3104010_1",
            ContactKind::Shield => self.ray_action.as_str(),
            ContactKind::Direct => self.hull_action.as_str(),
        };
        let break_core = !room
            .infinite
            .as_ref()
            .is_some_and(|rules| rules.phase() == crate::arena_infinite::ArenaPhase::Running);
        let outcome = match target_ticket {
            ticket if generator && kind != ContactKind::Shield => room.hit_generator_hull(
                ticket, target, self.damage, action.as_bytes(), self.attacker, origin, catalog,
            ),
            Some(ticket) => room.resolve_member_hit(
                ticket,
                target.block_hash,
                self.damage,
                action.as_bytes(),
                self.attacker,
                origin,
                break_core,
                catalog,
            ),
            None => room.resolve_bot_hit_from(
                self.attacker,
                target.target,
                target.block_hash,
                self.damage,
                action.as_bytes(),
                break_core,
                catalog,
            ),
        };
        if let Some(outcome) = outcome {
            room.reveal_after_damage(target.target);
            output.hits.push(CombatHit {
                outcome,
                attacker: self.attacker,
                weapon_type: WEAPON_TYPE,
            });
            return true;
        }
        false
    }
}
