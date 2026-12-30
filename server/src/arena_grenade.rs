//! Shared identity for a launcher effect and its body, plus grenade impacts.

use crate::arena::combat::{ActionRecord, CombatCatalog, SkillConfig, raycast};
use crate::arena::ArenaRoom;
use crate::arena_messages::combat_action;
use crate::munitions::Vec3;
use raycast::{pack, vector};
use rmpv::Value;
use crate::arena_skills::{PlacedKind, PlacedSkills};
use parry3d_f64::math::{Pose, Vector};
use parry3d_f64::shape::Shape;

/// Projectiles collide with saved geometry, but only a temporary combat
/// placement may participate in the HP ledger.
pub(crate) struct CombatCell {
    pub(crate) damageable: bool,
    pub(crate) guid: u64,
    pub(crate) owner: u64,
    pub(crate) pose: Pose,
    pub(crate) shape: &'static dyn Shape,
    pub(crate) bound: f64,
}

impl CombatCell {
    pub(super) fn direct_target(&self) -> Option<crate::munitions::SweepTarget> {
        self.damageable.then_some(crate::munitions::SweepTarget {
            player: 0, block: self.guid, team: 0,
        })
    }
}

pub(super) fn damage_direct_cell(
    room: &ArenaRoom, placed: &mut PlacedSkills, catalog: &CombatCatalog,
    shell: &super::MunitionShell, guid: u64, frames: &mut Vec<(u64, Vec<u8>)>,
) {
    let Some(item) = placed.get(guid) else { return };
    if !crate::arena::combat::hitscan::targetable_enemy(room, shell.intent.tank_guid, item.owner) {
        return;
    }
    let Some(damage) = catalog.weapon_damage(shell.weapon_type)
        .and_then(|row| row.damage_vs_building).filter(|&v| v > 0) else { return };
    let Some(hit) = placed.hit(guid, damage) else { return };
    let body = if hit.after_hp <= 0.0 {
        hit.item.destroy_frame()
    } else {
        let key = hit.item.block_hash.expect("combat cell has a native grid key");
        crate::arena_messages::sync_build_block_hp(u64::from(key), hit.after_hp.round() as u32)
    };
    frames.push((0, body));
}

pub(crate) fn combat_cells(scene: u32, placed: &PlacedSkills) -> Vec<CombatCell> {
    placed.iter().filter_map(|item| {
        let PlacedKind::BuildBlock { block_type } = item.kind else { return None };
        if item.hp <= 0.0 || item.max_hp <= 0.0 || item.block_hash.is_none() {
            return None;
        }
        let (pose, shape) = crate::arena_builder_visibility::builder_shape(
            scene, block_type, item.pos, item.rot,
        )?;
        Some(CombatCell {
            damageable: true,
            guid: item.guid, owner: item.owner, pose, shape,
            bound: shape.compute_local_bounding_sphere().radius,
        })
    }).collect()
}

pub(crate) fn projectile_cells(room: &ArenaRoom, placed: Option<&PlacedSkills>) -> Vec<CombatCell> {
    let scene = room.map_scene_id();
    if !room.is_creative() {
        return placed.map(|items| combat_cells(scene, items)).unwrap_or_default();
    }
    room.party_build.iter().flat_map(|map| map.iter()).filter_map(|block| {
        let (pose, shape) = crate::arena_builder_visibility::builder_shape(
            scene, block.block_type, block.coord, block.rotation,
        )?;
        Some(CombatCell {
            damageable: false, guid: block.guid, owner: block.owner, pose, shape,
            bound: shape.compute_local_bounding_sphere().radius,
        })
    }).collect()
}

/// Game 1624 HP updates and 1622 destruction precede the 510 emitter removal.
/// On scene 250 the 64 recovered removals all fall within 119.71 units of
/// an explosion. 51 of those cells were last reported at 3000 HP. This is
/// a fit for that scene, not a replacement for the vehicle damage curve.
pub(super) fn damage_cells(
    room: &ArenaRoom,
    shell: &super::MunitionShell,
    center: Vec3,
    cells: &[CombatCell],
    catalog: &CombatCatalog,
    placed: &mut PlacedSkills,
    frames: &mut Vec<(u64, Vec<u8>)>,
) {
    let Some(blast) = shell.grenade_blast else { return };
    let Some(base) = catalog.weapon_damage(shell.weapon_type)
        .and_then(|row| row.damage_vs_building) else { return };
    let origin = Vector::from_array(center.map(f64::from));
    let owner = shell.intent.tank_guid;
    let origin_map = room.map_scene_id() == 250 && shell.weapon_type == 4100;
    let radius = if origin_map { 120.0 } else { f64::from(blast.radius) };
    for cell in cells {
        if !cell.damageable || (cell.pose.translation - origin).length() > radius + cell.bound
            || !crate::arena::combat::hitscan::targetable_enemy(room, owner, cell.owner)
        {
            continue;
        }
        let distance = cell.shape.distance_to_point(&cell.pose, origin, true);
        if distance > radius {
            continue;
        }
        let damage = if origin_map { 3000 } else { blast.damage_at(base, distance as f32) };
        if damage == 0 {
            continue;
        }
        let Some(hit) = placed.hit(cell.guid, damage) else { continue };
        let key = hit.item.block_hash.expect("combat cell has a native grid key");
        frames.push((0, crate::arena_messages::sync_build_block_hp(
            u64::from(key), hit.after_hp.round() as u32,
        )));
        if hit.after_hp <= 0.0 {
            frames.push((0, hit.item.destroy_frame()));
        }
    }
}

/// The native block description and emit_3204010 distinguish two overlaps.
/// Near and far drops in decoded-editor-checkpoint have anchor distances of
/// 19.69 and about 52–55 respectively. The 30/60 envelopes and linear loss
/// are compatibility values, not radii or HP recovered from the client.
pub(super) fn glow_overlap(
    room: &ArenaRoom,
    shell: &super::MunitionShell,
    point: Vec3,
    center: Vec3,
    target: Option<crate::munitions::SweepTarget>,
    hits: &mut Vec<(super::BotShellHit, Option<(u64, u32)>)>,
) {
    use crate::arena::combat::{GrenadeBlast, is_core, is_shield_block, is_ult_shield_block};
    let direct = target.map(|hit| (hit.player, hit.block as u32));
    if direct.is_some_and(|(guid, key)| shield_skin(room, guid, key).is_some()) {
        return;
    }
    let stage = super::EmitterTier::glow(shell.muzzle, center);
    let radius = if matches!(stage, super::EmitterTier::GlowNear) { 30.0 } else { 60.0 };
    let blast = GrenadeBlast { radius };
    for hit in super::grenade_targets(room, shell.intent.tank_guid, point, radius, direct) {
        let Some(kind) = room.block_type_of(hit.target, hit.block_hash) else { continue };
        let exposed = room.generator_exposed(hit.target, hit.block_hash, kind);
        if !exposed && (is_shield_block(kind) || is_ult_shield_block(kind)) {
            continue;
        }
        let base = if is_core(kind) { shell.core_damage } else { shell.damage };
        let damage = blast.damage_at(base, hit.distance);
        if damage == 0 {
            continue;
        }
        let mut radial = shell.blast_hit(point, damage);
        radial.emitter_tier = Some(stage);
        radial.generator_hull = exposed;
        hits.push((radial, Some((hit.target, hit.block_hash))));
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LauncherShot {
    pub session: u32,
    skill_id: u64,
    block_type: u32,
    weapon_type: u32,
    hash: u32,
    mount: Vec3,
    barrel: u32,
    muzzle: Vec3,
    direction: Vec3,
    skin: u32,
    aggregate: Option<bool>,
}

impl LauncherShot {
    pub(crate) fn new(
        block_type: u32,
        weapon_type: u32,
        hash: u32,
        mount: Vec3,
        barrel: u32,
        muzzle: Vec3,
        direction: Vec3,
        skin: u32,
        aggregate: Option<bool>,
    ) -> Self {
        Self {
            session: raycast::session(),
            skill_id: crate::world::next_entity_guid(),
            block_type,
            weapon_type,
            hash,
            mount,
            barrel,
            muzzle,
            direction,
            skin,
            aggregate,
        }
    }

    fn fields(&self, pos: Vec3, hash: Value) -> Vec<(Value, Value)> {
        let mut fields = vec![
            ("skill_id".into(), self.skill_id.into()),
            ("barrel_idx".into(), self.barrel.into()),
            ("pos".into(), vector(pos)),
            ("shoot_dir".into(), vector(self.direction)),
            ("weapon_type".into(), self.weapon_type.into()),
            ("block_type".into(), self.block_type.into()),
            ("weapon_hash".into(), hash),
            ("weapon_pos".into(), vector(self.mount)),
            ("skin_type".into(), self.skin.into()),
        ];
        if let Some(aggregate) = self.aggregate {
            fields.push(("button_aggregate".into(), aggregate.into()));
        }
        fields
    }

    pub(crate) fn body_extra(&self) -> Vec<u8> {
        pack(self.fields(self.mount, self.hash.into()))
    }

    pub(crate) fn weapon_hash(&self) -> u32 {
        self.hash
    }

    pub(crate) fn muzzle_action(
        &self,
        catalog: &CombatCatalog,
        config: &SkillConfig,
        attacker: u64,
        block_guid: u64,
    ) -> Option<Vec<u8>> {
        let emitter = catalog.actions.get(catalog.emitter_action_id_for(config)?)?;
        let name = emitter["emit_actions"].as_array()?.iter()
            .filter_map(serde_json::Value::as_str)
            .find(|name| matches!(*name, "sfx_410001" | "sfx_601002" | "sfx_601102" | "sfx_320401001"))?;
        let force = emitter["force"].as_f64()? as f32 * super::BLOCK_SIZE;
        let mut fields = self.fields(self.muzzle, Value::Nil);
        fields.extend([
            ("force".into(), vector(self.direction.map(|v| v * force))),
            ("sfx_dir".into(), vector(self.direction)),
            ("sfx_attach_id".into(), attacker.into()),
            ("force_dir".into(), vector(self.direction.map(|v| -v))),
        ]);
        let mut data = vec![("skin_type".into(), self.skin.into())];
        if name == "sfx_320401001" {
            data.push(("pos".into(), vector(self.muzzle)));
        }
        let action = ActionRecord {
            action_type: name.as_bytes().to_vec(),
            attacker,
            block_guid,
            emit_guid: block_guid,
            target: 0,
            session: self.session,
            extra_args: pack(fields),
            data: pack(data),
        };
        Some(combat_action(&action).expect("bounded muzzle action"))
    }

    pub(crate) fn mine_contact(
        &self, attacker: u64, block_guid: u64, emit_guid: u64, point: Vec3, normal: Vec3,
    ) -> Vec<u8> {
        let mut fields = self.fields(point, self.hash.into());
        fields.extend([
            ("hit_pos".into(), vector(point)),
            ("hit_normal".into(), vector(normal)),
            ("sfx_dir".into(), vector(normal)),
            ("force_dir".into(), vector(normal)),
        ]);
        combat_action(&ActionRecord {
            action_type: b"sfx_601103".to_vec(),
            attacker,
            block_guid,
            emit_guid,
            target: 0,
            session: self.session,
            extra_args: pack(fields),
            data: pack(vec![("skin_type".into(), self.skin.into())]),
        }).expect("bounded mine contact action")
    }

    pub(crate) fn owner_recoil(
        &self, catalog: &CombatCatalog, config: &SkillConfig, attacker: u64, block_guid: u64,
    ) -> Vec<Vec<u8>> {
        catalog.named_recoil_actions(config).into_iter().map(|name| {
            let action = ActionRecord {
                action_type: name.into_bytes(),
                attacker,
                block_guid,
                emit_guid: 0,
                target: 0,
                session: self.session,
                extra_args: self.body_extra(),
                data: pack(vec![
                    ("pos".into(), vector(self.muzzle)),
                    ("dir".into(), vector(self.direction)),
                ]),
            };
            combat_action(&action).expect("bounded projectile recoil action")
        }).collect()
    }

    pub(super) fn impact(
        &self,
        room: &ArenaRoom,
        attacker: u64,
        block_guid: u64,
        emit_guid: u64,
        target: Option<(u64, u32)>,
        center: Vec3,
        contact: Vec3,
        normal: Vec3,
        first_target: Option<crate::munitions::SweepTarget>,
    ) -> Vec<Vec<u8>> {
        let visual_target = target.or_else(|| first_target.map(|t| (t.player, t.block as u32)));
        let mut fields = self.fields(contact, self.hash.into());
        fields.extend([
            ("hit_pos".into(), vector(contact)),
            ("hit_normal".into(), vector(normal)),
            ("sfx_dir".into(), vector(normal)),
            ("force_dir".into(), vector(normal)),
        ]);
        if let Some((_, key)) = visual_target.filter(|(_, key)| *key != 0) {
            fields.push(("tgt_block_hash".into(), key.into()));
        }
        let shield = target.and_then(|(guid, key)| shield_skin(room, guid, key));
        let glow = self.weapon_type == 3_204_010;
        // emit_3204010 travels straight at 2500 units/s. Before effect_time
        // (0.32 s) the native table uses 004. An ultimate shield always uses 003.
        let effect = if glow {
            if matches!(super::EmitterTier::glow(self.muzzle, center), super::EmitterTier::GlowNear)
                && !matches!(shield, Some((true, _))) {
                b"sfx_320401004".to_vec()
            } else {
                b"sfx_320401003".to_vec()
            }
        } else {
            b"sfx_410003".to_vec()
        };
        let mut action = ActionRecord {
            action_type: effect,
            attacker,
            block_guid,
            emit_guid,
            target: visual_target.map_or(0, |(guid, _)| guid),
            session: self.session,
            extra_args: pack(fields),
            data: pack(vec![
                ("pos".into(), vector(if glow { contact } else { center })),
                ("dir".into(), vector([0.0, 1.0, 0.0])),
                ("skin_type".into(), self.skin.into()),
            ]),
        };
        let mut frames = Vec::new();
        if !matches!(shield, Some((false, _))) {
            frames.push(combat_action(&action).expect("bounded projectile effect"));
        }
        if !glow && !matches!(shield, Some((false, _))) {
            action.action_type = b"sound_410001".to_vec();
            action.data = pack(vec![
                ("pos".into(), vector(contact)),
                ("skin_type".into(), self.skin.into()),
            ]);
            frames.push(combat_action(&action).expect("bounded grenade sound"));
        }
        if let Some((ultimate, skin)) = shield {
            action.action_type = if ultimate {
                b"sfx_330701001".to_vec()
            } else {
                b"sfx_560".to_vec()
            };
            action.data = pack(vec![
                ("pos".into(), vector(contact)),
                ("dir".into(), vector(normal)),
                ("skin_type".into(), skin.into()),
            ]);
            frames.push(combat_action(&action).expect("bounded shield impact"));
            if !ultimate {
                action.action_type = b"sfx_901002".to_vec();
                action.data = pack(vec![("skin_type".into(), skin.into())]);
                frames.push(combat_action(&action).expect("bounded shield binding"));
            }
            action.action_type = b"crosshair_anim".to_vec();
            action.data = pack(Vec::new());
            frames.push(combat_action(&action).expect("bounded shield feedback"));
        }
        frames
    }
}

// The shield branches use the struck module's skin, not the grenade's.
fn shield_skin(room: &ArenaRoom, target: u64, key: u32) -> Option<(bool, u32)> {
    let (block, plan) = if let Some(member) = room.members.values()
        .find(|member| member.player.id.get() as u64 == target)
    {
        (member.health.get(&key)?, &member.plan)
    } else {
        (room.bots.health(target)?.get(&key)?, room.bots.actor(target)?.blueprint())
    };
    let ultimate = crate::arena::combat::is_ult_shield_block(block.block_type);
    if room.generator_exposed(target, key, block.block_type) {
        return None;
    }
    if !ultimate && !crate::arena::combat::is_shield_block(block.block_type) {
        return None;
    }
    Some((ultimate, crate::arena_skills::block_skin_type(plan, block.block_guid)))
}
