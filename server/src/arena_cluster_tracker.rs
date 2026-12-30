//! Reconstructed 3104020 target-guided emitters.
//!
//! The component inherits `component_weapon._bullet_shoot`. The recovered
//! `emit_3104020` row supplies `force=40` and `max_distance=50000`, which the
//! base class scales to 400 scene units/s and 500,000 scene units. The static
//! lock limit is ten targets, not evidence of ten projectiles. A published
//! original-game measurement counts 24 projectiles when the normal weapon
//! fires at one target, so one normal salvo creates 24 independent emitters.
//! Player guide evidence says locking more enemies spreads that same volley
//! across them, so the salvo divides the 24 projectiles as evenly as possible
//! over the locked targets. The shop `3104021` and PK `3104022` skill rows have
//! the same `skill_cluster_bomb` type, interval, cooldown, range, charge time
//! and emitter graph as the base `3104020`, differing only in `lock_task`, so
//! all three use the same allocation. The exact remainder order still lacks a
//! direct original sample. The retained reference also advances the native
//! muzzle index with the shot number; the server alternates across synced
//! barrels whose direction points toward the selected target. The emit row
//! carries the exact `drag_coefficient`, `thrust`, `max_steering_v`, `mass`
//! and `up_force` fields consumed by the recovered generic
//! `xgame/system/bullet_steering.nxs` tick. The server applies that recovered
//! force/impulse formula to the hive. The client script's direct binding to
//! hive is not proven, so this is an evidence-based inference rather than a
//! recorded hive trajectory.
//!
//! The table gives a sphere of size 5, a 10 s emitter life, and a 100-unit
//! *detached-block* impulse. Its effect_time is zero but its native boundary
//! semantics are unknown. This implementation chooses the effect-contact
//! branch on a real contact. The static rows contain no HP or shield column;
//! the room wrapper settles the separately measured 40-point contact on any
//! hull block and, through the recovered emitter envelope, on other nearby
//! enemy hull blocks. Shield, building, split and vehicle force remain outside
//! this module's recovered data.
//!
//! Collision uses the project's existing Parry-backed shape casts, as used
//! by the EMP projectile. Parry is Apache-2.0:
//! <https://github.com/dimforge/parry/blob/v0.31.1/src/query/shape_cast/shape_cast.rs>.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use parry3d_f64::math::{Pose, Vector};
use parry3d_f64::query::{ShapeCastOptions, ShapeCastStatus, cast_shapes};
use parry3d_f64::shape::{Ball, Shape};

use crate::arena::combat::{
    CombatCatalog, CombatRequest, EmitterProfile, EquipmentControl,
    bomb_plane_flight::{alive, hostile, known_step},
    skill_emitter::SkillEmitter,
};
use crate::arena::{ArenaRoom, MemberId, Participation};
use crate::arena_geometry::ArenaGeometry;
use crate::arena_skills::{PlacedKind, PlacedSkills};
use crate::munitions::{Bounds, OutOfRange, SceneSweep, SweepHit, SweepTarget, Vec3};
use crate::arena::volley::{munition_tanks, projectile_scene::{ModuleBox, module_boxes}};

pub(crate) const WEAPON_TYPE: u32 = 3_104_020;
pub(crate) const SHOWROOM_TYPE: u32 = 3_104_021;
pub(crate) const VARIANT_SKILL: u32 = 3_104_022;
pub(crate) const TARGET_LIMIT: usize = 10;
pub(crate) const LOCK_RANGE: f32 = crate::arena::combat::LONG_LOCK_RANGE;
pub(crate) const MIN_LOCK_TIME: Duration = Duration::from_millis(2_500);
pub(crate) const PROJECTILE_RADIUS: f32 = 5.0;

pub(crate) const LIFETIME: Duration = Duration::from_secs(10);
/// `xgame/system/bullet_steering.nxs` runs its force and steering impulse
/// every `TICK_INTERVAL = 0.025` seconds.
const NATIVE_STEERING_STEP: f64 = 0.025;
const NATIVE_SCENE_SCALE: f32 = 10.0;
/// A published original-game measurement `BV1jQHverEHM` counts 24 projectiles
/// and concludes that a completed salvo deals 960 to a 1000-HP core, or 40 per
/// projectile. The uploader separately stresses that hive mainly damages
/// through splash, so this is not proof that only direct contacts count.
/// Module, shield and building values remain unrecovered.
pub(crate) const MEASURED_CORE_DAMAGE: u16 = 40;
/// Measured in `BV1jQHverEHM`: one normal hive cast at one target releases 24
/// independently counted projectiles. The same source establishes total core
/// damage 960, consistent with 24 contacts at 40 each.
pub(crate) const RECOVERED_SINGLE_TARGET_PROJECTILES: usize = 24;

/// Native `bullet_steering.tick` inputs recovered from `emit_3104020`.
///
/// The action's `mass` is the inverse mass used by the native collider. The
/// script converts scene velocity to internal velocity with
/// `1 / TANK_LEN_SCALE`, applies
/// `(damping + thrust + lift) * TANK_LEN_SCALE` as a force, and applies
/// `steering_v * TANK_LEN_SCALE / mass` as an impulse. Keeping the action's
/// inverse mass here reproduces that exact unit conversion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClusterDynamics {
    pub(crate) forward_speed: f32,
    pub(crate) up_speed: f32,
    pub(crate) thrust: f32,
    pub(crate) drag: f32,
    pub(crate) inverse_mass: f32,
    pub(crate) max_steering_v: f32,
    pub(crate) gravity: f32,
    pub(crate) lift_coefficient: f32,
    /// `emit.geom.size` maximum, the emitter envelope used by the contact
    /// `overlap_3104020` action. No distance-falloff field exists on the row.
    pub(crate) blast_radius: f32,
}

impl ClusterDynamics {
    pub(crate) fn from_profile(profile: EmitterProfile) -> Option<Self> {
        let forward_speed = profile.force?.max(0.0) * NATIVE_SCENE_SCALE;
        let thrust = profile.thrust?;
        let drag = profile.drag?;
        let inverse_mass = profile.mass?;
        let max_steering_v = profile.max_steering_v?;
        let blast_radius = profile.blast_radius?;
        (forward_speed > 0.0
            && thrust > 0.0
            && drag > 0.0
            && inverse_mass > 0.0
            && max_steering_v > 0.0
            && blast_radius > 0.0)
            .then_some(Self {
                forward_speed,
                up_speed: profile.up_force.unwrap_or(0.0) * NATIVE_SCENE_SCALE,
                thrust,
                drag,
                inverse_mass,
                max_steering_v,
                gravity: profile.gravity.unwrap_or(0.0) * NATIVE_SCENE_SCALE,
                lift_coefficient: profile.lift_coefficient.unwrap_or(0.0),
                blast_radius,
            })
    }

    fn mass(self) -> f32 {
        1.0 / self.inverse_mass
    }
}

/// The three-target footage shows four pairs approaching each target.
/// Rotate pairs for even splits. Keep the reference's per-shot remainder
/// distribution when whole pairs would unbalance the targets.
fn salvo_plan(kind: ClusterKind, targets: usize) -> Vec<usize> {
    if targets == 0 {
        return Vec::new();
    }
    if kind == ClusterKind::Unsupported {
        return (0..targets).collect();
    }
    let total = RECOVERED_SINGLE_TARGET_PROJECTILES;
    if targets > total {
        return (0..targets).collect();
    }
    let group = if total % (2 * targets) == 0 { 2 } else { 1 };
    (0..total).map(|shot| (shot / group) % targets).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClusterKind {
    Normal,
    /// Physical 3104021 in block_shop. Its borrowed action is private policy.
    Showroom,
    /// Skill-only replacement for the real physical block in pk_battle.
    ModeVariant,
    Unsupported,
}

pub(crate) fn classify(block_type: u32, weapon_type: u32) -> ClusterKind {
    match (block_type, weapon_type) {
        (WEAPON_TYPE, WEAPON_TYPE) => ClusterKind::Normal,
        (SHOWROOM_TYPE, SHOWROOM_TYPE) => ClusterKind::Showroom,
        (WEAPON_TYPE, VARIANT_SKILL) => ClusterKind::ModeVariant,
        _ => ClusterKind::Unsupported,
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum ClusterError {
    Unsupported,
    UnsupportedVariant,
    InvalidOwner,
    InvalidBarrel,
    InvalidTargetList,
    InvalidTarget(u64),
    OutOfRange(u64),
    Obstructed(u64),
    SceneUnavailable,
    CollisionQuery,
    InvalidTargetPose,
}

pub(crate) fn selected_targets(extra: &serde_json::Value) -> Result<Vec<u64>, ClusterError> {
    let list = extra
        .get("target_list")
        .and_then(serde_json::Value::as_array)
        .filter(|items| !items.is_empty() && items.len() <= TARGET_LIMIT)
        .ok_or(ClusterError::InvalidTargetList)?;
    let mut targets = Vec::with_capacity(list.len());
    for item in list {
        let target = item
            .as_u64()
            .filter(|id| *id != 0)
            .ok_or(ClusterError::InvalidTargetList)?;
        if targets.contains(&target) {
            return Err(ClusterError::InvalidTargetList);
        }
        targets.push(target);
    }
    Ok(targets)
}

fn target_position<F>(
    room: &ArenaRoom,
    owner: u64,
    target: u64,
    now: Instant,
    online: &F,
) -> Option<Vec3>
where
    F: Fn(MemberId) -> bool,
{
    if room.has_spec_perm_at(owner, crate::combat_status::COMBAT_SPEC_LOCK_BAN, now)
        || room.has_spec_perm_at(target, crate::combat_status::COMBAT_SPEC_LOCK_FREE, now)
        || room.has_spec_perm_at(target, crate::combat_status::COMBAT_SPEC_INVISIBLE, now)
    {
        return None;
    }
    hostile_position(room, owner, target, now, online)
}

fn hostile_position<F>(
    room: &ArenaRoom,
    owner: u64,
    target: u64,
    now: Instant,
    online: &F,
) -> Option<Vec3>
where
    F: Fn(MemberId) -> bool,
{
    if target == 0 || owner == target || !alive(room, target) {
        return None;
    }
    let position = if let Some((&ticket, member)) = room
        .members
        .iter()
        .find(|(_, member)| member.player.id.get() as u64 == target)
    {
        if !online(ticket)
            || !member.entered
            || member.dismantled
            || member.participation != Participation::Combat
            || member.protected_until.is_some_and(|until| now < until)
            || !member.health.values().any(|block| block.hp > 0)
            || !hostile(room, owner, target, false, now)
        {
            return None;
        }
        member.snapshot.pos
    } else {
        let actor = room.bots.actor(target)?;
        if !actor.is_alive()
            || room.bots.is_protected(target)
            || !hostile(room, owner, target, true, now)
        {
            return None;
        }
        actor.snapshot().pos
    };
    position
        .iter()
        .all(|value| value.is_finite())
        .then_some(position)
}

/// Prepared only. The caller publishes and stores these emitters only after
/// the same 3041 succeeds its existing equipment, resource and cadence gate.
pub(crate) struct ClusterLaunch {
    pub(crate) flight: ClusterFlight,
    pub(crate) frames: [Vec<u8>; 2],
}

pub(crate) fn prepare<F>(
    room: &ArenaRoom,
    catalog: &CombatCatalog,
    ticket: MemberId,
    request: &CombatRequest,
    scene: &ClusterScene<'_>,
    now: Instant,
    online: F,
) -> Result<Vec<ClusterLaunch>, ClusterError>
where
    F: Fn(MemberId) -> bool,
{
    let CombatRequest::Skill {
        tank_guid,
        block_guid,
        extra_kwargs,
    } = request
    else {
        return Err(ClusterError::Unsupported);
    };
    let targets = selected_targets(extra_kwargs)?;
    let member = room
        .members
        .get(&ticket)
        .ok_or(ClusterError::InvalidOwner)?;
    let owner = member.player.id.get() as u64;
    if scene.owner != owner
        || owner != *tank_guid
        || !online(ticket)
        || !member.entered
        || member.dismantled
        || member.participation != Participation::Combat
        || !alive(room, owner)
    {
        return Err(ClusterError::InvalidOwner);
    }
    let block = member
        .plan
        .plan
        .iter()
        .find(|block| block.id == *block_guid)
        .ok_or(ClusterError::Unsupported)?;
    let weapon = catalog
        .weapon(
            crate::blueprints::garage_mode(member.plan.id),
            block,
            EquipmentControl::Player,
        )
        .ok_or(ClusterError::Unsupported)?;
    let kind = classify(block.block_type, weapon.weapon_type_id);
    match kind {
        ClusterKind::Normal => {}
        ClusterKind::Showroom if room.match_type() == 402 => {}
        ClusterKind::ModeVariant if matches!(room.match_type(), 1200..=1202) => {}
        ClusterKind::ModeVariant => return Err(ClusterError::UnsupportedVariant),
        ClusterKind::Showroom | ClusterKind::Unsupported => return Err(ClusterError::Unsupported),
    }
    if weapon.config.component() != Some("skill_tracker")
        || !member
            .health
            .values()
            .any(|health| health.block_guid == block.id && health.hp > 0)
    {
        return Err(ClusterError::InvalidOwner);
    }
    let barrel = member
        .barrels
        .get(block_guid)
        .ok_or(ClusterError::InvalidBarrel)?;
    if extra_kwargs.get("select_barrel").is_some_and(|value| {
        value.as_i64() != Some(i64::from(barrel.selected))
    }) {
        return Err(ClusterError::InvalidBarrel);
    }
    // The native cluster row has two barrels and -1 selects no particular
    // index. Preserve the old one-barrel private input, but reject any other
    // count and never let an explicit index disagree with its snapshot.
    let count = barrel.positions.len();
    if !matches!(count, 1 | 2) || barrel.directions.len() != count {
        return Err(ClusterError::InvalidBarrel);
    }
    let indices: Vec<usize> = match barrel.selected {
        -1 => (0..count).collect(),
        index => {
            let index = usize::try_from(index).map_err(|_| ClusterError::InvalidBarrel)?;
            if index >= count {
                return Err(ClusterError::InvalidBarrel);
            }
            vec![index]
        }
    };
    let bounds = scene.bounds().ok_or(ClusterError::SceneUnavailable)?;
    let mut selected_targets = Vec::with_capacity(targets.len());
    for target in targets {
        let to = target_position(room, owner, target, now, &online)
            .ok_or(ClusterError::InvalidTarget(target))?;
        if !bounds.contains(to) {
            return Err(ClusterError::SceneUnavailable);
        }
        let mut valid_pose = false;
        let mut inside_scene = false;
        let mut within_range = false;
        let mut usable_barrels = Vec::new();
        let mut best: Option<(usize, f32)> = None;
        for &index in &indices {
            let Some((position, direction)) = SkillEmitter::barrel_pose(member, block, index) else {
                continue;
            };
            valid_pose = true;
            if !bounds.contains(position) {
                continue;
            }
            inside_scene = true;
            let delta: [f32; 3] = std::array::from_fn(|i| to[i] - position[i]);
            let distance_sq = delta.iter().map(|value| value * value).sum::<f32>();
            if !distance_sq.is_finite() || distance_sq <= 0.0 || distance_sq > LOCK_RANGE.powi(2) {
                continue;
            }
            within_range = true;
            let obstruction = scene.sweep(position, to);
            if let Some(issue) = scene.issue.get() {
                return Err(issue.into());
            }
            if obstruction.is_some_and(|hit| hit.target.is_none_or(|hit| hit.player != target)) {
                continue;
            }
            let distance = distance_sq.sqrt();
            let alignment = (0..3).map(|i| direction[i] * delta[i] / distance).sum::<f32>();
            if alignment > 0.0 {
                usable_barrels.push(index);
            }
            if best.is_none_or(|(_, score)| alignment > score) {
                best = Some((index, alignment));
            }
        }
        let Some((selected, _)) = best else {
            return Err(if !valid_pose {
                ClusterError::InvalidBarrel
            } else if !inside_scene {
                ClusterError::SceneUnavailable
            } else if !within_range {
                ClusterError::OutOfRange(target)
            } else {
                ClusterError::Obstructed(target)
            });
        };
        selected_targets.push((target, selected, usable_barrels));
    }
    let team = u32::from(room.combat_teams.get(&owner).copied().unwrap_or(0));
    let action = if matches!(kind, ClusterKind::Showroom | ClusterKind::ModeVariant) {
        // Neither variant has a recovered emitter action row. This family
        // action is private compatibility, not an original link. Preserve
        // the real weapon identifier in Game1042 and Game510.
        "emit_3104020"
    } else {
        catalog.emitter_action_id_for(&weapon.config).ok_or(ClusterError::Unsupported)?
    };
    let dynamics = catalog
        .emitter_profile_for_action(action)
        .and_then(ClusterDynamics::from_profile)
        .ok_or(ClusterError::Unsupported)?;
    let plan = salvo_plan(kind, selected_targets.len());
    let mut launches = Vec::with_capacity(plan.len());
    for (shot, target_index) in plan.into_iter().enumerate() {
        let (target, selected, usable_barrels) = &selected_targets[target_index];
        let index = if usable_barrels.is_empty() {
            *selected
        } else {
            usable_barrels[shot % usable_barrels.len()]
        };
        let (_, direction) =
            SkillEmitter::barrel_pose(member, block, index).ok_or(ClusterError::InvalidBarrel)?;
        let velocity = std::array::from_fn(|axis| {
            direction[axis] * dynamics.forward_speed
                + if axis == 1 { dynamics.up_speed } else { 0.0 }
        });
        let launch = SkillEmitter::prepare_from_barrel_with_velocity(
            catalog, member, block, &weapon, request, action, index, velocity,
        );
        let (emitter, frames) = launch.ok_or(ClusterError::InvalidBarrel)?;
        launches.push(ClusterLaunch {
            flight: ClusterFlight::new_admitted(emitter, team, *target, dynamics)?,
            frames,
        });
    }
    Ok(launches)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClusterSceneIssue {
    UnknownScene,
    CollisionQuery,
    InvalidTargetPose,
}

impl From<ClusterSceneIssue> for ClusterError {
    fn from(value: ClusterSceneIssue) -> Self {
        match value {
            ClusterSceneIssue::UnknownScene => Self::SceneUnavailable,
            ClusterSceneIssue::CollisionQuery => Self::CollisionQuery,
            ClusterSceneIssue::InvalidTargetPose => Self::InvalidTargetPose,
        }
    }
}

/// Shared by simultaneous projectiles until a module breaks or the tick ends.
pub(crate) struct ClusterHulls {
    modules: Vec<ModuleBox>,
    invalid: Vec<u64>,
}

impl ClusterHulls {
    pub(crate) fn new(room: &ArenaRoom) -> Self {
        let tanks = munition_tanks(room);
        let invalid = tanks.iter().filter(|tank| !tank.rotation.iter().all(|v| v.is_finite()))
            .map(|tank| tank.player).collect();
        Self { modules: module_boxes(room, &tanks), invalid }
    }
}

/// First contact against current map, known builder geometry and tank blocks.
/// This shape sweep excludes the launcher's own vehicle.
pub(crate) struct ClusterScene<'a> {
    geometry: &'a ArenaGeometry,
    hulls: &'a ClusterHulls,
    owner: u64,
    builders: Vec<(Pose, &'static dyn Shape)>,
    issue: Cell<Option<ClusterSceneIssue>>,
}

impl<'a> ClusterScene<'a> {
    pub(crate) fn new(
        room: &ArenaRoom,
        geometry: &'a ArenaGeometry,
        hulls: &'a ClusterHulls,
        owner: u64,
        placements: Option<&PlacedSkills>,
    ) -> Self {
        let mut blocks = BTreeMap::new();
        if let Some(party) = &room.party_build {
            for block in party.iter() {
                blocks.insert(block.guid, (block.block_type, block.coord, block.rotation));
            }
        }
        if let Some(placements) = placements {
            for item in placements.iter() {
                if let PlacedKind::BuildBlock { block_type } = item.kind {
                    blocks.insert(item.guid, (block_type, item.pos, item.rot));
                }
            }
        }
        let builders = blocks
            .into_values()
            .filter_map(|(kind, pos, rot)| {
                crate::arena_builder_visibility::builder_shape(room.map_scene_id(), kind, pos, rot)
            })
            .collect();
        Self {
            geometry,
            hulls,
            owner,
            builders,
            issue: Cell::new(None),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ClusterEnd {
    Contact {
        position: Vec3,
        normal: Vec3,
        target: Option<SweepTarget>,
    },
    Expired {
        position: Vec3,
    },
    OutOfRange {
        position: Vec3,
        reason: OutOfRange,
    },
    Cancelled {
        position: Vec3,
    },
}

pub(crate) struct ClusterTick {
    pub(crate) position: Vec3,
    pub(crate) velocity: Vec3,
    pub(crate) tracking: bool,
    /// Present exactly once. The caller sends Game110 before Game510.
    pub(crate) end: Option<ClusterEnd>,
}

pub(crate) struct ClusterFlight {
    pub(crate) emitter: SkillEmitter,
    pub(crate) selected_target: u64,
    dynamics: ClusterDynamics,
    position: Vec3,
    velocity: Vec3,
    carry: f64,
    age: f64,
    tracking: bool,
    finished: bool,
}

/// The action list is static-table data selected by a private contact rule.
/// drop_impulse applies only if a separate real damage event detaches a block.
pub(crate) struct ClusterActions {
    pub(crate) attacker: u64,
    pub(crate) block: u64,
    pub(crate) emitter: u64,
    pub(crate) selected_target: u64,
    pub(crate) contact_target: Option<SweepTarget>,
    pub(crate) names: &'static [&'static str],
    pub(crate) drop_impulse: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClusterShield {
    None,
    Ordinary,
    Ultimate,
}

fn cast_ball(
    shape_pose: &Pose,
    shape: &dyn Shape,
    projectile_pose: &Pose,
    velocity: Vector,
    ball: &Ball,
    distance: f32,
) -> Result<Option<f32>, ClusterSceneIssue> {
    match cast_shapes(
        shape_pose,
        Vector::ZERO,
        shape,
        projectile_pose,
        velocity,
        ball,
        ShapeCastOptions {
            max_time_of_impact: f64::from(distance),
            stop_at_penetration: true,
            ..ShapeCastOptions::default()
        },
    ) {
        Ok(Some(hit))
            if matches!(
                hit.status,
                ShapeCastStatus::Failed | ShapeCastStatus::OutOfIterations
            ) =>
        {
            Err(ClusterSceneIssue::CollisionQuery)
        }
        Ok(Some(hit)) if hit.time_of_impact.is_finite() && hit.time_of_impact >= 0.0 => {
            Ok(Some(hit.time_of_impact as f32))
        }
        Ok(None) => Ok(None),
        _ => Err(ClusterSceneIssue::CollisionQuery),
    }
}

impl SceneSweep for ClusterScene<'_> {
    fn bounds(&self) -> Option<Bounds> {
        let bounds = self.geometry.known_bounds();
        Some(Bounds {
            min: bounds.min,
            max: bounds.max,
        })
    }

    fn sweep(&self, from: Vec3, to: Vec3) -> Option<SweepHit> {
        if self.issue.get().is_some() {
            return None;
        }
        let delta: Vec3 = std::array::from_fn(|i| to[i] - from[i]);
        let distance = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !distance.is_finite() {
            self.issue.set(Some(ClusterSceneIssue::CollisionQuery));
            return None;
        }
        if distance <= f32::EPSILON {
            return None;
        }
        let direction = delta.map(|v| v / distance);
        let Some((allowed, _)) =
            known_step(self.geometry.known_bounds(), from, direction, distance)
        else {
            self.issue.set(Some(ClusterSceneIssue::UnknownScene));
            return None;
        };
        let Some(world) =
            self.geometry
                .sphere_cast_distance(from, direction, allowed, PROJECTILE_RADIUS)
        else {
            self.issue.set(Some(ClusterSceneIssue::UnknownScene));
            return None;
        };
        let mut best: Option<(f32, Option<SweepTarget>)> =
            (world < allowed).then_some((world, None));
        let projectile =
            Pose::translation(f64::from(from[0]), f64::from(from[1]), f64::from(from[2]));
        let velocity = Vector::new(
            f64::from(direction[0]),
            f64::from(direction[1]),
            f64::from(direction[2]),
        );
        let ball = Ball::new(f64::from(PROJECTILE_RADIUS));
        for (pose, shape) in &self.builders {
            match cast_ball(pose, *shape, &projectile, velocity, &ball, allowed) {
                Ok(Some(at)) if best.as_ref().is_none_or(|(old, _)| at < *old) => {
                    best = Some((at, None))
                }
                Ok(_) => {}
                Err(issue) => {
                    self.issue.set(Some(issue));
                    return None;
                }
            }
        }
        if self.hulls.invalid.iter().any(|&id| id != self.owner) {
            self.issue.set(Some(ClusterSceneIssue::InvalidTargetPose));
            return None;
        }
        let half_step = velocity * (0.5 * f64::from(allowed));
        let mid = projectile.translation + half_step;
        for part in &self.hulls.modules {
            let span = (part.pose.translation - mid).abs() - half_step.abs();
            if part.target.player == self.owner || span.max_element() > part.bound + ball.radius {
                continue;
            }
            match cast_ball(&part.pose, &part.shape, &projectile, velocity, &ball, allowed) {
                Ok(Some(at)) if best.as_ref().is_none_or(|(old, _)| at < *old) => {
                    best = Some((at, Some(part.target)));
                }
                Ok(_) => {}
                Err(issue) => {
                    self.issue.set(Some(issue));
                    return None;
                }
            }
        }
        best.map(|(at, target)| SweepHit {
            distance: at,
            point: std::array::from_fn(|i| from[i] + direction[i] * at),
            // The room geometry supplies distance, not a surface normal.
            normal: direction.map(|v| -v),
            target,
        })
    }
}

fn clip_to_bounds(bounds: Bounds, from: Vec3, to: Vec3) -> Vec3 {
    if bounds.contains(to) {
        return to;
    }
    let mut fraction = 1.0_f32;
    for axis in 0..3 {
        let delta = to[axis] - from[axis];
        if to[axis] < bounds.min[axis] {
            fraction = fraction.min((bounds.min[axis] - from[axis]) / delta);
        } else if to[axis] > bounds.max[axis] {
            fraction = fraction.min((bounds.max[axis] - from[axis]) / delta);
        }
    }
    std::array::from_fn(|i| from[i] + (to[i] - from[i]) * fraction.clamp(0.0, 1.0))
}

fn vec_add(left: Vec3, right: Vec3) -> Vec3 {
    std::array::from_fn(|axis| left[axis] + right[axis])
}

fn vec_sub(left: Vec3, right: Vec3) -> Vec3 {
    std::array::from_fn(|axis| left[axis] - right[axis])
}

fn vec_scale(value: Vec3, factor: f32) -> Vec3 {
    value.map(|component| component * factor)
}

fn vec_length(value: Vec3) -> f32 {
    value.iter().map(|component| component * component).sum::<f32>().sqrt()
}

fn vec_normalized(value: Vec3) -> Option<Vec3> {
    let length = vec_length(value);
    (length.is_finite() && length > f32::EPSILON).then(|| value.map(|component| component / length))
}

struct FlightScene<'a> {
    scene: &'a dyn SceneSweep,
    bounds: Bounds,
    target: u64,
    target_position: Option<Vec3>,
}

impl SceneSweep for FlightScene<'_> {
    fn bounds(&self) -> Option<Bounds> {
        Some(self.bounds)
    }
    fn sweep(&self, from: Vec3, to: Vec3) -> Option<SweepHit> {
        self.scene
            .sweep(from, clip_to_bounds(self.bounds, from, to))
    }
    fn target_position(&self, target: u64) -> Option<Vec3> {
        (target == self.target)
            .then_some(self.target_position)
            .flatten()
    }
}

impl ClusterFlight {
    fn new_admitted(
        emitter: SkillEmitter,
        _team: u32,
        target: u64,
        dynamics: ClusterDynamics,
    ) -> Result<Self, ClusterError> {
        let position = emitter.pose.pos;
        let velocity = emitter.pose.velocity;
        Ok(Self {
            emitter,
            selected_target: target,
            dynamics,
            position,
            velocity,
            carry: 0.0,
            age: 0.0,
            tracking: true,
            finished: false,
        })
    }

    pub(crate) fn move_muzzle(
        &mut self,
        original: crate::client_gameplay::ClientSnapshot,
        current: crate::client_gameplay::ClientSnapshot,
    ) {
        use crate::arena::volley::{local_world_position, player_emitter_rotation, quaternion_rotate};
        let [x, y, z, w] = original.rotation;
        let inverse = [-x, -y, -z, w];
        let offset = std::array::from_fn(|i| self.position[i] - original.pos[i]);
        self.position = local_world_position(current, quaternion_rotate(inverse, offset));
        let direction = quaternion_rotate(
            current.rotation, quaternion_rotate(inverse, self.emitter.direction),
        );
        self.velocity = direction.map(|v| v * self.dynamics.forward_speed);
        self.velocity[1] += self.dynamics.up_speed;
        self.emitter.direction = direction;
        self.emitter.pose.frame_cnt = current.frame_cnt;
        self.emitter.pose.pos = self.position;
        self.emitter.pose.rotation = player_emitter_rotation(direction);
        self.emitter.pose.velocity = self.velocity;
    }

    pub(crate) fn blast_radius(&self) -> f32 {
        self.dynamics.blast_radius
    }

    /// The caller supplies elapsed room time, fresh colliders and current
    /// session eligibility on every tick. A lost lock is not reacquired.
    pub(crate) fn advance<F>(
        &mut self,
        elapsed: Duration,
        room: &ArenaRoom,
        scene: &ClusterScene<'_>,
        now: Instant,
        online: F,
    ) -> Result<ClusterTick, ClusterError>
    where
        F: Fn(MemberId) -> bool,
    {
        let owner = self.emitter.owner;
        if scene.owner != owner {
            return Err(ClusterError::InvalidOwner);
        }
        let target = self.selected_target;
        let tick = self.advance_with(elapsed, scene, || {
            target_position(room, owner, target, now, &online)
        });
        if let Some(issue) = scene.issue.get() {
            self.finished = true;
            return Err(issue.into());
        }
        Ok(tick)
    }

    fn advance_with(
        &mut self,
        elapsed: Duration,
        scene: &dyn SceneSweep,
        get_target: impl Fn() -> Option<Vec3>,
    ) -> ClusterTick {
        let mut end = None;
        self.carry += elapsed.as_secs_f64();
        let step = NATIVE_STEERING_STEP;
        while !self.finished && self.carry + 1e-9 >= step {
            self.carry -= step;
            let Some(bounds) = scene
                .bounds()
                .filter(|bounds| bounds.contains(self.position))
            else {
                end = Some(ClusterEnd::OutOfRange {
                    position: self.position,
                    reason: OutOfRange::OutsideBounds,
                });
                break;
            };
            let target_pos = if self.tracking {
                get_target().filter(|position| bounds.contains(*position))
            } else {
                None
            };
            let Some(target_pos) = target_pos else {
                self.tracking = false;
                // `bullet_steering.tick` emits `bullet_explode` and destroys
                // the entity when its target entity is no longer available.
                end = Some(ClusterEnd::Contact {
                    position: self.position,
                    normal: [0.0, 1.0, 0.0],
                    target: None,
                });
                break;
            };
            let query = FlightScene {
                scene,
                bounds,
                target: self.selected_target,
                target_position: Some(target_pos),
            };

            // `xgame/system/bullet_steering.nxs::tick` works in internal
            // velocity units (`scene / TANK_LEN_SCALE`). The action `mass`
            // is the inverse collider mass, so `mass = 1 / inverse_mass`.
            let mass = self.dynamics.mass();
            let mut internal = self.velocity.map(|value| value / NATIVE_SCENE_SCALE);
            let speed = vec_length(internal);
            let heading = vec_normalized(internal).unwrap_or(self.emitter.direction);
            let damping = vec_scale(heading, -speed * self.dynamics.drag);
            let thrust = vec_scale(heading, self.dynamics.thrust);
            let lift_len = (speed * speed * self.dynamics.lift_coefficient)
                .min(self.dynamics.gravity * mass)
                .max(0.0);
            let lift = [0.0, lift_len, 0.0];
            let force = vec_add(vec_add(damping, thrust), lift);
            let acceleration = vec_scale(force, NATIVE_SCENE_SCALE / mass);
            internal = vec_add(internal, vec_scale(acceleration, step as f32));

            let to_target = vec_sub(target_pos, self.position);
            let distance = vec_length(to_target);
            let target_direction = vec_normalized(to_target).unwrap_or(heading);
            let max_velocity = vec_scale(
                target_direction,
                self.dynamics.thrust / self.dynamics.drag,
            );
            let mut steering = vec_scale(
                vec_sub(max_velocity, internal),
                1.0 / (distance / 30.0).max(1.0),
            );
            let steering_len = vec_length(steering);
            if steering_len > self.dynamics.max_steering_v {
                steering = vec_scale(
                    steering,
                    self.dynamics.max_steering_v / steering_len,
                );
            }
            let impulse = vec_scale(steering, NATIVE_SCENE_SCALE / mass);
            internal = vec_add(internal, vec_scale(impulse, 1.0 / mass));
            self.velocity = vec_scale(internal, NATIVE_SCENE_SCALE);

            let start = self.position;
            let to = vec_add(start, vec_scale(self.velocity, step as f32));
            if let Some(hit) = query.sweep(start, to) {
                self.position = hit.point;
                if let Some(direction) = vec_normalized(vec_sub(hit.point, start)) {
                    self.emitter.direction = direction;
                }
                end = Some(ClusterEnd::Contact {
                    position: hit.point,
                    normal: hit.normal,
                    target: hit.target,
                });
            } else if !bounds.contains(to) {
                self.position = clip_to_bounds(bounds, start, to);
                end = Some(ClusterEnd::OutOfRange {
                    position: self.position,
                    reason: OutOfRange::OutsideBounds,
                });
            } else {
                self.position = to;
                if let Some(direction) = vec_normalized(self.velocity) {
                    self.emitter.direction = direction;
                }
            }

            self.age += step;
            if end.is_none() && self.age + 1e-9 >= LIFETIME.as_secs_f64() {
                end = Some(ClusterEnd::Expired {
                    position: self.position,
                });
            }
            if end.is_some() {
                break;
            }
        }
        if end.is_some() {
            self.finished = true;
            self.velocity = [0.0; 3];
        }
        self.emitter.pose.pos = self.position;
        self.emitter.pose.velocity = self.velocity;
        self.emitter.pose.rotation =
            crate::arena::volley::player_emitter_rotation(self.emitter.direction);
        ClusterTick {
            position: self.position,
            velocity: self.velocity,
            tracking: self.tracking,
            end,
        }
    }

    pub(crate) fn cancel(&mut self) -> Option<ClusterEnd> {
        if self.finished {
            return None;
        }
        self.finished = true;
        self.velocity = [0.0; 3];
        self.emitter.pose.velocity = self.velocity;
        Some(ClusterEnd::Cancelled {
            position: self.position,
        })
    }

    /// Enemy and live-block status are rechecked at actual contact. The
    /// caller supplies shield classification from its current shield state.
    pub(crate) fn impact_actions<F>(
        &self,
        room: &ArenaRoom,
        target: Option<SweepTarget>,
        shield: ClusterShield,
        now: Instant,
        online: F,
    ) -> ClusterActions
    where
        F: Fn(MemberId) -> bool,
    {
        let enemy = target.is_some_and(|hit| {
            let valid_target =
                hostile_position(room, self.emitter.owner, hit.player, now, &online).is_some();
            let Ok(hash) = u32::try_from(hit.block) else {
                return false;
            };
            let valid_block = if let Some(member) = room
                .members
                .values()
                .find(|member| member.player.id.get() as u64 == hit.player)
            {
                member.health.get(&hash).is_some_and(|block| block.hp > 0)
            } else {
                room.bots
                    .health(hit.player)
                    .and_then(|health| health.get(&hash))
                    .is_some_and(|block| block.hp > 0)
            };
            valid_target && valid_block
        });
        self.contact_actions(
            target,
            enemy,
            if enemy { shield } else { ClusterShield::None },
        )
    }

    fn contact_actions(
        &self,
        target: Option<SweepTarget>,
        enemy: bool,
        shield: ClusterShield,
    ) -> ClusterActions {
        let names: &'static [&'static str] = if shield == ClusterShield::Ultimate {
            &[
                "sfx_310402003",
                "sound_310402",
                "sfx_330701001",
                "destroy_server_emitter",
                "crosshair_anim",
            ]
        } else if shield == ClusterShield::Ordinary {
            &[
                "sfx_310402003",
                "sound_310402",
                "overlap_3104020",
                "damage_3104020",
                "destroy_server_emitter",
                "sfx_901002",
                "crosshair_anim",
            ]
        } else if enemy {
            &[
                "sfx_310402003",
                "sound_310402",
                "overlap_3104020",
                "damage_3104020",
                "destroy_server_emitter",
            ]
        } else {
            &[
                "sfx_310402003",
                "sound_310402",
                "overlap_3104020",
                "destroy_server_emitter",
            ]
        };
        ClusterActions {
            attacker: self.emitter.owner,
            block: self.emitter.block,
            emitter: self.emitter.guid,
            selected_target: self.selected_target,
            contact_target: target,
            names,
            drop_impulse: (enemy && shield != ClusterShield::Ultimate).then_some(100.0),
        }
    }

    /// Encode presentation records only. The caller handles emitter removal;
    /// the detached-block impulse is metadata, not a vehicle force or HP hit.
    pub(crate) fn impact_frames(
        &self,
        actions: &ClusterActions,
        position: Vec3,
        session: u32,
    ) -> Result<Vec<Vec<u8>>, crate::fields::FieldError> {
        let vector = |values: Vec3| {
            rmpv::Value::Map(vec![
                ("custom_packb_type".into(), "vector".into()),
                (
                    "value".into(),
                    rmpv::Value::Array(
                        values
                            .into_iter()
                            .map(|value| f64::from(value).into())
                            .collect(),
                    ),
                ),
            ])
        };
        let pack = |fields| {
            let mut data = Vec::new();
            rmpv::encode::write_value(&mut data, &rmpv::Value::Map(fields))
                .expect("encoding MsgPack into a Vec cannot fail");
            data
        };
        let point = vector(position);
        let direction = vector(self.emitter.direction.map(|value| -value));
        let mut frames = Vec::new();
        for name in actions.names.iter().copied().filter(|name| {
            matches!(
                *name,
                "sfx_310402003"
                    | "sound_310402"
                    | "sfx_901002"
                    | "sfx_330701001"
                    | "crosshair_anim"
            )
        }) {
            let record = crate::arena::combat::ActionRecord {
                action_type: name.as_bytes().to_vec(),
                attacker: actions.attacker,
                block_guid: actions.block,
                emit_guid: actions.emitter,
                target: actions.contact_target.map_or(0, |hit| hit.player),
                session,
                extra_args: pack(vec![
                    ("hit_pos".into(), point.clone()),
                    ("skin_type".into(), self.emitter.skin.into()),
                ]),
                data: pack(vec![
                    ("pos".into(), point.clone()),
                    ("dir".into(), direction.clone()),
                    ("skin_type".into(), self.emitter.skin.into()),
                ]),
            };
            frames.push(crate::arena_messages::combat_action(&record)?);
        }
        Ok(frames)
    }
}


