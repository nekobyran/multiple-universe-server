//! Autonomous fire for player-deployed projection tanks.
//!
//! Native player auto guns report their own contacts in Game3049.  The
//! `weapon_big_auto_gun` on a projection is excluded from that local firing
//! loop, so this path uses the room's existing tank/triangle sweep and hit
//! settlement. The projection emits the two observed Game1038 actions while
//! damage and match credit belong to the player who placed it.

#[path = "identity_lobby_play.rs"]
mod lobby_play;

#[path = "identity_projection_motion.rs"]
mod motion;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::{IdentityCore, IdentityError, modes, unix_millis};
use crate::arena::combat::{self, EquipmentControl};
use crate::arena::{ArenaRoom, Participation, RoomId};
use crate::arena_skills::{PlacedItem, PlacedKind};
use crate::munitions_scene::MunitionScene;
use crate::trial_messages::BlueprintBlock;

/// `info_skill_const.BIG_AUTO_GUN_SHOOT_INTERVAL`, in seconds.
const SHOT_INTERVAL: Duration = Duration::from_millis(500);
/// Recovered deployment rule from maintenance notices 3169 and 3170.
const DEPLOYMENT_TIME: Duration = Duration::from_millis(1500);

#[derive(Default)]
pub(super) struct ProjectionSchedule {
    guns: BTreeMap<(RoomId, u64), ProjectionGun>,
    lobby_play: lobby_play::LobbyPlaySchedule,
}

struct ProjectionGun {
    motion: motion::Motion,
    block: BlueprintBlock,
    spawn: Vec<Vec<u8>>,
    target: Option<u64>,
    last_shot: Option<Instant>,
    barrel: u32,
}

impl ProjectionSchedule {
    pub(super) fn bind(&mut self, room: RoomId, item: &PlacedItem, block: BlueprintBlock, spawn: Vec<Vec<u8>>, frame: u32) {
        self.guns.insert((room, item.guid), ProjectionGun {
            motion: motion::Motion::new(item, frame),
            block, spawn, target: None, last_shot: None, barrel: 0,
        });
    }

    /// Preserve the live Game1000 block IDs on late entry. Re-instantiating
    /// the blueprint would make the next Game1038 refer to an unknown gun.
    pub(super) fn snapshot(
        &self, room_id: RoomId, room: &ArenaRoom, item: &PlacedItem, viewer: u64,
    ) -> Vec<Vec<u8>> {
        let gun = &self.guns[&(room_id, item.guid)];
        let team = |id| room.combat_teams.get(&id).copied().filter(|id| *id != 0);
        let hostile = viewer != item.owner
            && !team(viewer).zip(team(item.owner)).is_some_and(|(a, b)| a == b);
        let mut frames = gun.spawn.clone();
        frames.insert(1, crate::arena_messages::sync_hostile_summon(item.guid, hostile));
        let pose = gun.motion.pose();
        crate::arena_messages::set_projection_pose(&mut frames[0], &pose);
        frames.push(crate::arena_messages::physics_full(item.guid, &pose));
        if item.hp < item.max_hp && let Some(hash) = item.block_hash {
            frames.push(crate::arena_messages::combat_hp(item.guid, hash, item.hp.round() as u16));
        }
        if let Some(target) = gun.target
            && room.target_block_center(target, combat::grid_position_key([0; 3])).is_some()
        {
            frames.push(crate::arena_bot_runtime::track(item.guid, Some(target)));
        }
        frames
    }

    pub(crate) fn discard_room(&mut self, room_id: RoomId) {
        self.guns.retain(|key, _| key.0 != room_id);
    }

    fn retain(&mut self, live: &BTreeSet<(RoomId, u64)>) {
        self.guns.retain(|key, _| live.contains(key));
    }
}

impl ProjectionGun {
    fn retarget(&mut self, turret: u64, target: u64) -> Option<Vec<u8>> {
        (self.target.replace(target) != Some(target))
            .then(|| crate::arena_bot_runtime::track(turret, Some(target)))
    }

    fn ready(&self, turret: &PlacedItem, now: Instant) -> bool {
        match self.last_shot {
            None => now >= turret.created + DEPLOYMENT_TIME,
            Some(last) => now >= last + SHOT_INTERVAL,
        }
    }

    fn fire(
        &mut self,
        now: Instant,
        turret: &PlacedItem,
        weapon: &combat::EquippedWeapon,
        target: u64,
        target_block: u64,
        hit_pos: [f32; 3],
    ) -> Result<[Vec<u8>; 2], IdentityError> {
        use combat::raycast::{pack, session, vector};
        let actions = weapon.config.start_action.as_array().ok_or(IdentityError::Protocol)?;
        let ray = actions.first().and_then(|v| v.as_str())
            .filter(|name| name.starts_with("raycast_emit_")).ok_or(IdentityError::Protocol)?;
        let update = actions.iter().filter_map(|v| v.as_str())
            .find(|name| *name == "big_auto_gun_update_target").ok_or(IdentityError::Protocol)?;
        let grid = <[i16; 3]>::try_from(self.block.position.as_slice())
            .map_err(|_| IdentityError::Protocol)?;
        let args = pack(vec![
            ("skill_id".into(), crate::world::next_entity_guid().into()),
            ("hit_pos".into(), vector(hit_pos)),
            ("block_type".into(), self.block.block_type.into()),
            ("barrel_idx".into(), self.barrel.into()),
            ("target_block_id".into(), target_block.into()),
            ("target_guid_for_auto_gun".into(), target.into()),
            ("pos".into(), vector(turret.pos)),
            ("button_aggregate".into(), false.into()),
            ("is_robot_skill".into(), true.into()),
            ("weapon_type".into(), weapon.weapon_type_id.into()),
            ("shoot_dir".into(), rmpv::Value::Nil),
            ("weapon_hash".into(), combat::grid_position_key(grid).into()),
            ("weapon_pos".into(), vector(turret.pos)),
            ("skin_type".into(), 0.into()),
        ]);
        let serial = session();
        let frame = |name: &str, data| {
            crate::arena_messages::combat_action(&combat::ActionRecord {
                action_type: name.as_bytes().to_vec(),
                attacker: turret.guid,
                block_guid: self.block.id,
                emit_guid: 0,
                target: 0,
                session: serial,
                extra_args: args.clone(),
                data,
            }).map_err(|_| IdentityError::Protocol)
        };
        let frames = [
            frame(ray, pack(vec![("barrel_idx".into(), self.barrel.into())]))?,
            frame(update, pack(Vec::new()))?,
        ];
        let count = if weapon.config.skill_type.as_deref() == Some("skill_big_auto_gun_4_barrel") {
            4
        } else {
            2
        };
        self.barrel = (self.barrel + 1) % count;
        self.last_shot = Some(now);
        Ok(frames)
    }
}

/// The recorded 1061 targets the core even with closer side modules.
/// Preserve cover and collision checks independently of that preference.
fn contact(
    room: &mut ArenaRoom,
    mode: Option<&modes::ModeMatch>,
    geometry: &crate::arena_geometry::ArenaGeometry,
    placed: &PlacedItem,
    range: f32,
) -> Option<(u64, u32)> {
    let team = |guid| {
        mode.and_then(|entry| entry.participant_team(guid))
            .or_else(|| room.combat_teams.get(&guid).copied())
    };
    let permitted = |guid: u64| {
        guid != placed.owner
            && room.hostile_action_allowed(placed.owner, guid)
            && mode
                .and_then(|entry| entry.participant_alive(guid))
                .unwrap_or(true)
            && room.combat_alive.get(&guid) != Some(&false)
            && room
                .infinite
                .as_ref()
                .and_then(|rules| rules.competitor(guid))
                .is_none_or(|entry| entry.alive)
            && !team(placed.owner)
                .zip(team(guid))
                .is_some_and(|(a, b)| a == b)
    };
    let mut tanks = crate::arena::volley::munition_tanks(room);
    tanks.retain(|tank| {
        tank.player != placed.owner
            && !team(placed.owner)
                .zip(team(tank.player))
                .is_some_and(|(a, b)| a == b)
    });
    let now = Instant::now();
    let eligible: BTreeSet<_> = tanks.iter().map(|tank| tank.player)
        .filter(|&guid| permitted(guid)
            && super::bot_targetable_at(room, guid, now)
            && !room.is_revive_protected(guid)
            && !room.has_spec_perm(guid, crate::combat_status::COMBAT_SPEC_IMMUTE))
        .collect();
    if eligible.is_empty() {
        return None;
    }
    let terrain = MunitionScene::from_shared(room.munitions.ensure_mesh(geometry)?);
    crate::arena::volley::projectile_scene::projection_contact(
        room, geometry, &terrain, &tanks, placed.pos, range, &eligible,
    )
}

impl IdentityCore {
    pub(super) fn tick_projection_combat(&mut self, now: Instant) -> Result<(), IdentityError> {
        self.tick_projection_motion(now)?;
        let projections: Vec<_> = self
            .skill_placements
            .iter()
            .flat_map(|(room, placed)| {
                placed.iter().filter_map(move |item| {
                    matches!(item.kind, PlacedKind::Projection { .. })
                        .then(|| (*room, item.clone()))
                })
            })
            .collect();
        let live = projections
            .iter()
            .map(|(room, placed)| (*room, placed.guid))
            .collect();
        self.projection_schedule.retain(&live);

        for (room_id, placed) in projections {
            let Some(gun) = self.projection_schedule.guns.get_mut(&(room_id, placed.guid)) else {
                continue;
            };
            if !gun.ready(&placed, now)
                || self
                    .mode_matches
                    .get(&room_id)
                    .is_some_and(|mode| mode.is_preparing_capture() || mode.is_ended())
                || self
                    .skill_placements
                    .get(&room_id)
                    .and_then(|items| items.get(placed.guid))
                    .is_none()
            {
                continue;
            }
            let (weapon_type, performance, outcome, recipients, target) = {
                let Some(room) = self.rooms.get_mut(room_id) else {
                    continue;
                };
                if room
                    .infinite
                    .as_ref()
                    .is_some_and(|rules| rules.phase() == crate::arena_infinite::ArenaPhase::Ended)
                {
                    continue;
                }
                let Some(owner) = room.members.values().find(|member| {
                    member.player.id.get() as u64 == placed.owner
                        && member.entered
                        && member.participation == Participation::Combat
                        && !member.dismantled
                }) else {
                    continue;
                };
                let mode = self.mode_matches.get(&room_id);
                if mode.and_then(|mode| mode.participant_alive(placed.owner)) == Some(false)
                    || room.combat_alive.get(&placed.owner) == Some(&false)
                    || room
                        .infinite
                        .as_ref()
                        .and_then(|rules| rules.competitor(placed.owner))
                        .is_some_and(|entry| !entry.alive)
                {
                    continue;
                }
                let garage = crate::blueprints::garage_mode(owner.plan.id);
                let Some(weapon) = self.config.combat.weapon(
                    garage, &gun.block, EquipmentControl::AutonomousRobot,
                ).filter(|weapon| weapon.config.weapon_component.as_deref() == Some("weapon_big_auto_gun")) else {
                    continue;
                };
                let Some(range) = weapon.config.max_distance.filter(|value| *value > 0.0) else {
                    continue;
                };
                let Some(damage) =
                    combat::reported_shot_damage(weapon.weapon_type_id, weapon.config.damage)
                else {
                    continue;
                };
                let action = self
                    .config
                    .combat
                    .damage_action_id(weapon.weapon_type_id)
                    .map(str::as_bytes)
                    .map(Vec::from);
                let Some(action) = action else {
                    continue;
                };
                let scene_geometry = room.geometry.clone();
                let geometry = scene_geometry.as_deref().unwrap_or(&self.arena_geometry);
                let Some((target, block_hash)) = contact(
                    room,
                    mode,
                    geometry,
                    &placed,
                    range * crate::arena::volley::BLOCK_SIZE,
                ) else {
                    continue;
                };
                let rules_running = room.infinite.as_ref().is_some_and(|rules| {
                    rules.phase() == crate::arena_infinite::ArenaPhase::Running
                });
                let ticket = room.members.iter().find_map(|(ticket, member)| {
                    (member.player.id.get() as u64 == target).then_some(*ticket)
                });
                // Resolve the native block id before a lethal hit removes it.
                let health = match ticket {
                    Some(key) => room.members.get(&key).map(|member| &member.health),
                    None => room.bots.health(target),
                };
                let Some(target_block) = health.and_then(|blocks| blocks.get(&block_hash))
                    .map(|block| block.block_guid) else { continue };
                let Some(hit_pos) = room.target_block_center(target, block_hash) else { continue };
                let outcome = room.resolve_physical_hit(
                    ticket, combat::hitscan::HitTarget { target, block_hash }, damage,
                    &action, placed.owner, placed.pos, !rules_running, &self.config.combat,
                );
                let Some(outcome) = outcome else {
                    continue;
                };
                let recipients = room
                    .members
                    .iter()
                    .filter_map(|(ticket, member)| {
                        (member.entered && member.participation == Participation::Combat)
                            .then_some(*ticket)
                    })
                    .collect::<Vec<_>>();
                (
                    weapon.weapon_type_id,
                    gun.fire(now, &placed, &weapon, target, target_block, hit_pos)?,
                    outcome,
                    recipients,
                    target,
                )
            };
            let [ray, update] = performance;
            let track = gun.retarget(placed.guid, target);
            for &ticket in &recipients {
                let mut launch: Vec<_> = track.iter().cloned().collect();
                launch.push(ray.clone());
                self.deliver(ticket, launch)?;
            }
            let tick = self.room_hit_tick(
                room_id,
                outcome,
                crate::arena_infinite::DamageSource::shot_by(placed.owner, weapon_type),
                unix_millis()? as f64 / 1000.0,
            )?;
            self.apply_arena_tick(room_id, None, tick)?;
            for ticket in recipients {
                self.deliver(ticket, vec![update.clone()])?;
            }
        }
        self.tick_lobby_play(now)?;
        Ok(())
    }
}


