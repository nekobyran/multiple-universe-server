//! Continuous projectile sweeps against the room mesh and occupied module cells.
//! Uses the same Parry shapes and scene-unit conversion as other room weapons.

use std::collections::{BTreeMap, BTreeSet};

use parry3d_f64::math::{Pose, Rotation, Vector};
use parry3d_f64::query::{Ray, RayCast, ShapeCastOptions, ShapeCastStatus, cast_shapes};
use parry3d_f64::shape::{Ball, Cuboid, Shape};

use super::{ArenaRoom, BLOCK_SIZE, MunitionScene, TankColliders};
use crate::arena::{attachment, combat};
use crate::arena_geometry::ArenaGeometry;
use crate::munitions::{Bounds, SceneSweep, SweepHit, SweepTarget, Vec3};

pub(crate) struct ModuleBox {
    pub(crate) target: SweepTarget,
    pub(crate) pose: Pose,
    pub(crate) shape: Cuboid,
    pub(crate) bound: f64,
}

pub(super) struct ProjectileWorld<'a> {
    geometry: &'a ArenaGeometry,
    modules: Vec<ModuleBox>,
    grenade_surfaces: BTreeSet<(u64, u64)>,
    pub(super) cells: Vec<super::grenade::CombatCell>,
}

pub(super) struct ProjectileScene<'a> {
    world: &'a ProjectileWorld<'a>,
    scene: MunitionScene,
    owner: u64,
    team: Option<u32>,
}

fn rotation(q: [f32; 4]) -> Rotation {
    let [x, y, z, w] = q.map(f64::from);
    let length = (x * x + y * y + z * z + w * w).sqrt();
    if length > f64::EPSILON {
        Rotation::from_xyzw(x / length, y / length, z / length, w / length)
    } else {
        Rotation::IDENTITY
    }
}

fn vector([x, y, z]: Vec3) -> Vector {
    Vector::new(f64::from(x), f64::from(y), f64::from(z))
}

/// Aim at each vehicle's core before trying exposed parts. The aim point
/// and the first block on that ray are separate, especially with armor.
pub(crate) fn projection_contact(
    room: &ArenaRoom,
    geometry: &ArenaGeometry,
    terrain: &MunitionScene,
    tanks: &[TankColliders],
    origin: Vec3,
    range: f32,
    eligible: &BTreeSet<u64>,
) -> Option<(u64, u32)> {
    let bounds = terrain.bounds()?;
    if !bounds.contains(origin) {
        return None;
    }
    let world = ProjectileWorld::new(room, geometry, tanks);
    let from = vector(origin);
    let mut candidates = Vec::new();
    for part in &world.modules {
        let target = part.target;
        if !eligible.contains(&target.player) {
            continue;
        }
        let center = part.pose.translation;
        let distance = (center - from).length();
        if distance <= f64::EPSILON || distance > f64::from(range) + part.bound {
            continue;
        }
        let core = room.block_type_of(target.player, target.block as u32).is_some_and(combat::is_core);
        candidates.push((!core, distance, target.player, center));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    for (_, distance, vehicle, center) in candidates {
        let ray = Ray::new(from, (center - from) / distance);
        let mut limit = distance.min(f64::from(range));
        let mut first = None;
        for part in &world.modules {
            if let Some(t) = part.shape.cast_ray(&part.pose, &ray, limit, true) {
                limit = t;
                first = Some(part.target);
            }
        }
        let Some(hit) = first.filter(|hit| hit.player == vehicle) else { continue };
        let point = (from + ray.dir * limit).to_array().map(|x| x as f32);
        if bounds.contains(point) && terrain.sweep(origin, point).is_none() {
            return Some((hit.player, hit.block as u32));
        }
    }
    None
}

/// Return the first face, including the outer cells of a long weapon.
/// An aim through a hole must continue to the module behind it.
pub(crate) fn module_ray_distance(
    from: Vec3,
    direction: Vec3,
    reach: f32,
    anchor: Vec3,
    body: [f32; 4],
    delta: Option<[f32; 4]>,
    parts: &[(Vec3, Vec3)],
) -> Option<f32> {
    let orientation = rotation(body) * delta.map_or(Rotation::IDENTITY, rotation);
    let ray = Ray::new(vector(from), vector(direction));
    let mut best = None;
    for &(offset, half) in parts {
        let center = vector(anchor) + orientation * vector(offset) * f64::from(BLOCK_SIZE);
        let pose = Pose::from_parts(center, orientation);
        let shape = Cuboid::new(vector(half) * f64::from(BLOCK_SIZE));
        if let Some(distance) = shape.cast_ray(&pose, &ray, f64::from(best.unwrap_or(reach)), true) {
            best = Some(distance as f32);
        }
    }
    best
}

/// Both ballistic and cluster projectiles must hit the same occupied cells.
pub(crate) fn module_boxes(room: &ArenaRoom, tanks: &[TankColliders]) -> Vec<ModuleBox> {
    let mut modules = Vec::new();
    let mut shapes = BTreeMap::new();
    for tank in tanks {
        let body = rotation(tank.rotation);
        let member = room.members.iter()
            .find(|(_, member)| member.player.id.get() as u64 == tank.player);
        let rotary = member.and_then(|(ticket, _)| room.rotary.get(ticket));
        let plan = member.map(|(_, member)| &member.plan)
            .or_else(|| room.bots.actor(tank.player).map(|actor| actor.blueprint()));
        let blocks: BTreeMap<_, _> = plan.into_iter().flat_map(|plan| &plan.plan)
            .filter_map(|block| {
                let grid = <[i16; 3]>::try_from(block.position.as_slice()).ok()?;
                Some((u64::from(combat::grid_position_key(grid)), (block, grid)))
            }).collect();
        for collider in &tank.blocks {
            let target = SweepTarget { player: tank.player, team: tank.team, block: collider.block };
            let mut append = |center: Vector, rotation: Rotation, half: Vector| {
                modules.push(ModuleBox {
                    target,
                    pose: Pose::from_parts(center, rotation),
                    shape: Cuboid::new(half),
                    bound: half.length(),
                });
            };
            let Some((block, grid)) = blocks.get(&collider.block) else {
                // Controlled vehicles supply their own world-space boxes.
                append(vector(collider.center), body, vector(collider.half_extents));
                continue;
            };
            let (anchor, orientation) = match rotary.and_then(|state| state.local_pose(*grid)) {
                Some((center, delta)) => (
                    vector(tank.position) + body * vector(center) * f64::from(BLOCK_SIZE),
                    body * rotation(delta),
                ),
                None => (vector(collider.center), body),
            };
            let parts = shapes.entry((block.block_type, block.rotation)).or_insert_with(|| {
                attachment::occupied_boxes(block.block_type, block.rotation)
                    .unwrap_or_else(|| vec![([0.0; 3], [0.5; 3])])
            });
            for &(offset, half) in parts.iter() {
                append(
                    anchor + orientation * vector(offset) * f64::from(BLOCK_SIZE),
                    orientation,
                    vector(half) * f64::from(BLOCK_SIZE),
                );
            }
        }
    }
    modules
}

impl<'a> ProjectileWorld<'a> {
    pub(super) fn new(room: &ArenaRoom, geometry: &'a ArenaGeometry, tanks: &[TankColliders]) -> Self {
        let modules = module_boxes(room, tanks);
        // Non-hostile vehicles in free build still have solid geometry.
        // Restrict this to player pairs, never practice targets or the owner.
        let mut grenade_surfaces = BTreeSet::new();
        if room.is_creative() {
            for &owner in room.munitions.owners.keys() {
                if !room.members.values().any(|m| m.player.id.get() as u64 == owner) {
                    continue;
                }
                for member in room.members.values() {
                    let target = member.player.id.get() as u64;
                    let friendly = room.combat_teams.get(&owner)
                        .zip(room.combat_teams.get(&target)).is_some_and(|(a, b)| a == b);
                    if target != owner && (friendly || !room.hostile_action_allowed(owner, target)) {
                        grenade_surfaces.insert((owner, target));
                    }
                }
            }
        }
        Self { geometry, modules, grenade_surfaces, cells: Vec::new() }
    }

    pub(super) fn for_owner(&self, scene: MunitionScene, owner: u64) -> ProjectileScene<'_> {
        let team = self.modules.iter().find(|item| item.target.player == owner)
            .map(|item| item.target.team);
        ProjectileScene { world: self, scene, owner, team }
    }
}

impl SceneSweep for ProjectileScene<'_> {
    fn sweep(&self, from: Vec3, to: Vec3) -> Option<SweepHit> {
        let mut best = self.scene.sweep(from, to);
        if self.world.cells.is_empty() {
            return best;
        }
        let start = vector(from);
        let delta = vector(to) - start;
        let length = delta.length();
        if length <= f64::EPSILON {
            return best;
        }
        let ray = Ray::new(start, delta / length);
        for cell in &self.world.cells {
            let limit = best.map_or(length, |hit| f64::from(hit.distance));
            if (cell.pose.translation - start).length() > limit + cell.bound {
                continue;
            }
            if let Some(hit) = cell.shape.cast_ray_and_get_normal(&cell.pose, &ray, limit, true) {
                best = Some(SweepHit {
                    distance: hit.time_of_impact as f32,
                    point: ray.point_at(hit.time_of_impact).to_array().map(|v| v as f32),
                    normal: hit.normal.to_array().map(|v| v as f32),
                    target: cell.direct_target(),
                });
            }
        }
        best
    }

    fn sweep_sphere(&self, from: Vec3, to: Vec3, radius: f32) -> Option<SweepHit> {
        self.cast_ball(from, to, radius, false)
    }

    fn sweep_grenade(&self, from: Vec3, to: Vec3, radius: f32) -> Option<SweepHit> {
        self.cast_ball(from, to, radius, true)
    }

    fn grenade_bounces_on(&self, target: SweepTarget) -> bool {
        target.player == 0 || self.world.grenade_surfaces.contains(&(self.owner, target.player))
    }

    fn ground_height(&self, at: Vec3) -> Option<f32> {
        self.scene.ground_height(at)
    }

    fn bounds(&self) -> Option<Bounds> {
        self.scene.bounds()
    }

    fn target_position(&self, player: u64) -> Option<Vec3> {
        self.scene.target_position(player)
    }

    fn shooter_position(&self, player: u64) -> Option<Vec3> {
        self.scene.shooter_position(player)
    }

    fn target_within(&self, at: Vec3, radius: f32) -> Option<SweepTarget> {
        self.scene.target_within(at, radius)
    }
}

impl ProjectileScene<'_> {
    fn cast_ball(&self, from: Vec3, to: Vec3, radius: f32, grenade: bool) -> Option<SweepHit> {
        if radius <= 0.0 {
            return self.sweep(from, to);
        }
        let start = vector(from);
        let delta = vector(to) - start;
        let length = delta.length();
        if length <= f64::EPSILON {
            return None;
        }
        let ball = Ball::new(f64::from(radius));
        let origin = Pose::from_parts(start, Rotation::IDENTITY);
        let mut best: Option<SweepHit> = None;
        let mut consider = |pose: &Pose, shape: &dyn Shape, target: Option<SweepTarget>| {
            let hit = cast_shapes(
                pose, Vector::ZERO, shape, &origin, delta, &ball,
                ShapeCastOptions {
                    max_time_of_impact: 1.0,
                    stop_at_penetration: target.is_some_and(|t| !grenade || !self.grenade_bounces_on(t)),
                    ..ShapeCastOptions::default()
                },
            ).map_err(|_| ())?;
            let Some(hit) = hit else { return Ok(()) };
            if matches!(hit.status, ShapeCastStatus::Failed | ShapeCastStatus::OutOfIterations) {
                return Err(());
            }
            let distance = (length * hit.time_of_impact) as f32;
            if best.is_some_and(|old| old.distance <= distance) {
                return Ok(());
            }
            let center = start + delta * hit.time_of_impact;
            let normal = pose.rotation * hit.normal1;
            best = Some(SweepHit {
                distance,
                point: center.to_array().map(|v| v as f32),
                normal: normal.to_array().map(|v| v as f32),
                target,
            });
            Ok(())
        };
        // Retain the legacy sampled query only if a shape cast cannot converge.
        if consider(&Pose::IDENTITY, self.world.geometry.projectile_mesh(), None).is_err() {
            return self.scene.sweep_sphere(from, to, radius);
        }
        let mid = start + delta * 0.5;
        let extent = delta.abs() * 0.5;
        for cell in &self.world.cells {
            let span = (cell.pose.translation - mid).abs() - extent;
            // Carry the temporary building identity through the sweep. It
            // supports a grenade but does not run the SCN contact action.
            let target = cell.direct_target();
            if span.max_element() <= cell.bound + f64::from(radius)
                && consider(&cell.pose, cell.shape, target).is_err()
            {
                return self.scene.sweep_sphere(from, to, radius);
            }
        }
        for part in &self.world.modules {
            if part.target.player == self.owner
                || (self.team == Some(part.target.team)
                    && !(grenade && self.grenade_bounces_on(part.target)))
            {
                continue;
            }
            let span = (part.pose.translation - mid).abs() - extent;
            if span.max_element() > part.bound + f64::from(radius) {
                continue;
            }
            if consider(&part.pose, &part.shape, Some(part.target)).is_err() {
                return self.scene.sweep_sphere(from, to, radius);
            }
        }
        best
    }
}
