//! 3404010 projectile flight and direct-impact effects for the private server.
//!
//! The recovered emitter supplies force 200, sphere size 7, range 500 cells,
//! lifetime 1.5 s and an effect-time field of 0.75 s. `component_weapon`
//! inherits the base `_bullet_shoot`, which converts action force and range to
//! 2000 scene units/s and 5000 units. The trap rows have no `inertia_scale`,
//! so host inertia is zero. The 340401004 effect and upward force belong to
//! the mature ball. The expired emitter leaves a separately owned area. The
//! venture module handles both blocks using weapon 5005010.
//!
//! The existing munition engine advances fixed-step flight. Sphere casts use
//! the existing Parry 0.31.1 dependency, Apache-2.0:
//! <https://github.com/dimforge/parry/blob/v0.31.1/src/query/shape_cast/shape_cast.rs>.

use std::cell::Cell;
use std::time::{Duration, Instant};

use parry3d_f64::math::{Pose, Rotation, Vector};
use parry3d_f64::query::{ShapeCastOptions, ShapeCastStatus, cast_shapes};
use parry3d_f64::shape::{Ball, Cuboid};

use super::{
    ActionRecord, CombatCatalog, CombatHit, CombatRequest, EquippedWeapon,
    bomb_plane_flight::{hostile, known_step},
    raycast,
    skill_emitter::SkillEmitter,
};
use crate::arena::{ArenaMember, ArenaRoom};
use crate::arena::volley::grenade::CombatCell;
use crate::arena_geometry::ArenaGeometry;
use crate::arena_infinite::{ArenaFrame, ArenaPhase};
use crate::arena_messages;
use crate::munitions::{
    Bounds, MunitionEngine, MunitionError, MunitionEvent, MunitionId, MunitionKind, MunitionOrigin,
    MunitionSpec, OutOfRange, SceneSweep, SweepHit, SweepTarget, Vec3,
};
use crate::munitions_scene::{TankColliders, vehicle_local_vector};
use crate::trial_messages::BlueprintBlock;

// 3404010 in decoded-public-search: vx/vy/vz each retain 0.9 per 30 Hz step.
const EMP_DRAG: f32 = 3.0;

#[path = "arena_emp_trap_venture.rs"]
pub(crate) mod venture;

#[path = "arena_energy_area.rs"]
pub(crate) mod area;

pub(crate) const WEAPON: u32 = 3_404_010;
const DAMAGE_ACTION: &[u8] = b"damage_3404010_1";

pub(crate) fn manages(block_type: u32, weapon_type: u32) -> bool {
    block_type == WEAPON && weapon_type == WEAPON
}

#[derive(Debug)]
pub(crate) enum EmpLaunchError {
    Unsupported,
    MissingEmitterFields,
    InvalidEmitter,
    Munition(MunitionError),
}

impl From<MunitionError> for EmpLaunchError {
    fn from(error: MunitionError) -> Self {
        Self::Munition(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmpFlightIssue {
    UnknownScene,
    CollisionQuery,
    InvalidTargetPose,
    NonMonotonicTime,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum EmpEnd {
    Collision {
        position: Vec3,
        target: Option<SweepTarget>,
        in_effect_window: bool,
    },
    Expired {
        position: Vec3,
    },
    OutOfRange {
        position: Vec3,
        reason: OutOfRange,
    },
}

pub(crate) struct EmpTick {
    pub(crate) position: Vec3,
    pub(crate) velocity: Vec3,
    pub(crate) end: Option<EmpEnd>,
}

pub(crate) struct EmpProjectile {
    pub(crate) emitter: SkillEmitter,
    engine: MunitionEngine,
    id: MunitionId,
    origin: Vec3,
    speed: f32,
    radius: f32,
    force: f32,
    effect_time: f32,
    remaining: Duration,
    pub(crate) bounced: bool,
    steps: u32,
    pub(crate) last_tick: Instant,
    finished: bool,
}

/// Call only after the existing 3040/3041 equipment, ammunition and cadence
/// checks. The caller stores the projectile in the room and broadcasts frames.
pub(crate) fn prepare(
    catalog: &CombatCatalog,
    member: &ArenaMember,
    block: &BlueprintBlock,
    weapon: &EquippedWeapon,
    request: &CombatRequest,
    team: u32,
    now: Instant,
) -> Result<(EmpProjectile, super::skill_emitter::AmmoLaunch), EmpLaunchError> {
    if !manages(block.block_type, weapon.weapon_type_id)
        || weapon.config.skill_type.as_deref() != Some("skill_emp_trap")
    {
        return Err(EmpLaunchError::Unsupported);
    }
    let (emitter, frames) = SkillEmitter::prepare_ammunition(catalog, member, block, weapon, request)
        .ok_or(EmpLaunchError::InvalidEmitter)?;
    let projectile = EmpProjectile::from_emitter(
        catalog,
        block.id,
        block.block_type,
        weapon,
        emitter,
        team,
        now,
    )?;
    Ok((projectile, frames))
}

fn projectile_parts(
    catalog: &CombatCatalog,
    weapon: &EquippedWeapon,
) -> Result<(f32, f32, f32, f32, f32, f32), EmpLaunchError> {
    let profile = catalog
        .attack_emitter(&weapon.config)
        .ok_or(EmpLaunchError::MissingEmitterFields)?;
    if profile.geom_type != Some(0) {
        return Err(EmpLaunchError::MissingEmitterFields);
    }
    let speed = profile
        .force
        .or(weapon.config.muzzle_velocity)
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or(EmpLaunchError::MissingEmitterFields)?
        * crate::arena::volley::BLOCK_SIZE;
    let radius = profile
        .blast_radius
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or(EmpLaunchError::MissingEmitterFields)?;
    let lifetime = profile
        .lifetime
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or(EmpLaunchError::MissingEmitterFields)?;
    let max_range = profile
        .max_range
        .or(weapon.config.max_distance)
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or(EmpLaunchError::MissingEmitterFields)?
        * crate::arena::volley::BLOCK_SIZE;
    let action = catalog
        .actions
        .get("emit_3404010")
        .ok_or(EmpLaunchError::MissingEmitterFields)?;
    let effect_time = action
        .get("effect_time")
        .and_then(serde_json::Value::as_f64)
        .map(|v| v as f32)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or(EmpLaunchError::MissingEmitterFields)?;
    let force = catalog
        .actions
        .get("force_3404010")
        .and_then(|v| v.get("value"))
        .and_then(serde_json::Value::as_f64)
        .map(|v| v as f32)
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or(EmpLaunchError::MissingEmitterFields)?;
    Ok((speed, radius, lifetime, max_range, effect_time, force))
}

impl EmpProjectile {
    pub(crate) fn growth(&self) -> f32 {
        (self.steps as f32 * crate::arena::BOT_TICK_SECONDS / self.effect_time).min(1.0)
    }

    /// Build the ordinary EMP body from an already validated player or robot
    /// emitter. The recovered action supplies speed, radius, lifetime, range,
    /// effect window and force; cadence and replay remain caller-owned.
    pub(crate) fn from_emitter(
        catalog: &CombatCatalog,
        block_id: u64,
        block_type: u32,
        weapon: &EquippedWeapon,
        emitter: SkillEmitter,
        team: u32,
        now: Instant,
    ) -> Result<EmpProjectile, EmpLaunchError> {
        if !manages(block_type, weapon.weapon_type_id)
            || weapon.config.skill_type.as_deref() != Some("skill_emp_trap")
        {
            return Err(EmpLaunchError::Unsupported);
        }
        let (speed, radius, lifetime, max_range, effect_time, force) =
            projectile_parts(catalog, weapon)?;
        let origin = emitter.pose.pos;
        let mut engine = MunitionEngine::new(crate::arena::BOT_TICK_SECONDS)?;
        let spec = MunitionSpec {
            kind: MunitionKind::LineProjectile,
            speed,
            drag: EMP_DRAG,
            max_range,
            // Lifetime is clamped by the wrapper so the last segment can reach
            // the 1.5 s deadline. Friendly bodies still physically block flight.
            friendly_fire: true,
            ..MunitionSpec::NONE
        };
        let (id, _) = engine.fire(
            MunitionOrigin {
                owner: emitter.owner,
                team,
                weapon: u64::from(weapon.weapon_type_id),
                block: block_id,
            },
            spec,
            origin,
            emitter.direction,
            None,
        )?;
        Ok(EmpProjectile {
            emitter,
            engine,
            id,
            origin,
            speed,
            radius,
            force,
            effect_time,
            remaining: Duration::from_secs_f32(lifetime),
            bounced: false,
            steps: 0,
            last_tick: now,
            finished: false,
        })
    }
}

/// The engine asks for one segment at a time. The known spherical emitter
/// geometry is swept against the room mesh and existing vehicle-cell boxes.
/// Ordinary balls also stop on live combat placements, unlike terrain bounces.
struct EmpSweep<'a> {
    cells: &'a [CombatCell],
    persistent: bool,
    touched: Cell<bool>,
    geometry: &'a ArenaGeometry,
    tanks: &'a [TankColliders],
    owner: u64,
    radius: f32,
    issue: Cell<Option<EmpFlightIssue>>,
}

impl SceneSweep for EmpSweep<'_> {
    fn line_restitution(&self) -> Option<f32> {
        if !self.persistent {
            return None;
        }
        self.touched.set(true);
        Some(0.4)
    }

    fn sweep(&self, from: Vec3, to: Vec3) -> Option<SweepHit> {
        let delta: Vec3 = std::array::from_fn(|i| to[i] - from[i]);
        let distance = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
        if distance <= f32::EPSILON {
            return None;
        }
        let direction = delta.map(|v| v / distance);
        let Some((allowed, _)) =
            known_step(self.geometry.known_bounds(), from, direction, distance)
        else {
            self.issue.set(Some(EmpFlightIssue::UnknownScene));
            return None;
        };
        let Some((scene_distance, normal)) =
            self.geometry
                .sphere_cast_contact(from, direction, allowed, self.radius)
        else {
            self.issue.set(Some(EmpFlightIssue::UnknownScene));
            return None;
        };
        let mut best: Option<(f32, Option<SweepTarget>)> =
            (scene_distance < allowed).then_some((scene_distance, None));
        let projectile_pose =
            Pose::translation(f64::from(from[0]), f64::from(from[1]), f64::from(from[2]));
        let velocity = Vector::new(
            f64::from(direction[0]),
            f64::from(direction[1]),
            f64::from(direction[2]),
        );
        let ball = Ball::new(f64::from(self.radius));
        for cell in self.cells {
            let limit = best.map_or(allowed, |(at, _)| at);
            if (cell.pose.translation - projectile_pose.translation).length()
                > cell.bound + f64::from(limit + self.radius)
            {
                continue;
            }
            let result = cast_shapes(
                &cell.pose, Vector::ZERO, cell.shape, &projectile_pose, velocity, &ball,
                ShapeCastOptions {
                    max_time_of_impact: f64::from(limit),
                    stop_at_penetration: true,
                    ..ShapeCastOptions::default()
                },
            );
            match result {
                Ok(None) => {}
                Ok(Some(hit)) if hit.time_of_impact.is_finite() => {
                    // A placement is itself the target entity, with no tank block hash.
                    best = Some((hit.time_of_impact as f32, Some(SweepTarget {
                        player: cell.guid, team: 0, block: 0,
                    })));
                }
                _ => {
                    self.issue.set(Some(EmpFlightIssue::CollisionQuery));
                    return None;
                }
            }
        }
        for tank in self.tanks.iter().filter(|tank| tank.player != self.owner) {
            let [x, y, z, w] = tank.rotation.map(f64::from);
            let length = (x * x + y * y + z * z + w * w).sqrt();
            if !length.is_finite() {
                self.issue.set(Some(EmpFlightIssue::InvalidTargetPose));
                return None;
            }
            let rotation = if length <= f64::from(f32::EPSILON) {
                Rotation::IDENTITY
            } else {
                Rotation::from_xyzw(x / length, y / length, z / length, w / length)
            };
            for block in &tank.blocks {
                let [x, y, z] = block.center.map(f64::from);
                let [hx, hy, hz] = block.half_extents.map(f64::from);
                let pose = Pose::from_parts(Vector::new(x, y, z), rotation);
                let cube = Cuboid::new(Vector::new(hx, hy, hz));
                let result = cast_shapes(
                    &pose,
                    Vector::ZERO,
                    &cube,
                    &projectile_pose,
                    velocity,
                    &ball,
                    ShapeCastOptions {
                        max_time_of_impact: f64::from(allowed),
                        stop_at_penetration: true,
                        ..ShapeCastOptions::default()
                    },
                );
                let hit = match result {
                    Ok(Some(hit))
                        if matches!(
                            hit.status,
                            ShapeCastStatus::Failed | ShapeCastStatus::OutOfIterations
                        ) =>
                    {
                        self.issue.set(Some(EmpFlightIssue::CollisionQuery));
                        return None;
                    }
                    Ok(Some(hit)) if hit.time_of_impact.is_finite() => hit,
                    Ok(None) => continue,
                    _ => {
                        self.issue.set(Some(EmpFlightIssue::CollisionQuery));
                        return None;
                    }
                };
                let at = hit.time_of_impact as f32;
                if best.as_ref().is_none_or(|(current, _)| at < *current) {
                    best = Some((
                        at,
                        Some(SweepTarget {
                            player: tank.player,
                            team: tank.team,
                            block: block.block,
                        }),
                    ));
                }
            }
        }
        best.map(|(distance, target)| SweepHit {
            distance,
            point: std::array::from_fn(|i| from[i] + direction[i] * distance),
            normal: if target.is_none() { normal } else { direction.map(|v| -v) },
            target,
        })
    }

    fn bounds(&self) -> Option<Bounds> {
        let bounds = self.geometry.known_bounds();
        Some(Bounds {
            min: bounds.min,
            max: bounds.max,
        })
    }
}

impl EmpProjectile {


    pub(crate) fn advance_scene(
        &mut self,
        geometry: &ArenaGeometry,
        tanks: &[TankColliders],
        cells: &[CombatCell],
        now: Instant,
    ) -> Result<EmpTick, EmpFlightIssue> {
        if self.finished {
            return Ok(EmpTick {
                position: self.emitter.pose.pos,
                velocity: [0.0; 3],
                end: None,
            });
        }
        let Some(elapsed) = now.checked_duration_since(self.last_tick) else {
            return Err(EmpFlightIssue::NonMonotonicTime);
        };
        let scene = EmpSweep {
            cells,
            persistent: self.emitter.weapon_type == WEAPON,
            touched: Cell::new(false),
            geometry,
            tanks,
            owner: self.emitter.owner,
            radius: self.radius,
            issue: Cell::new(None),
        };
        let events = if scene.persistent {
            // A late room tick can cross both the first wall and the original
            // flight deadline. Re-evaluate the deadline at each physics step.
            let step = Duration::from_nanos(1_000_000_000 / u64::from(crate::arena::SCENE_PHYSICS_HZ));
            let mut events = Vec::new();
            while self.last_tick + step <= now {
                self.last_tick += step;
                self.steps += 1;
                self.remaining = self.remaining.saturating_sub(step);
                events = self.engine.step(&scene);
                if scene.touched.get() && !self.bounced {
                    self.bounced = true;
                    self.remaining = Duration::from_secs(3);
                }
                if self.remaining < step {
                    self.remaining = Duration::ZERO;
                }
                if self.remaining.is_zero() || !events.is_empty() || scene.issue.get().is_some() {
                    break;
                }
            }
            events
        } else {
            self.last_tick = now;
            let elapsed = elapsed.min(self.remaining);
            self.remaining = self.remaining.saturating_sub(elapsed);
            self.engine.advance(elapsed.as_secs_f32(), &scene)
        };
        if let Some(issue) = scene.issue.get() {
            self.finished = true;
            return Err(issue);
        }
        let mut end = None;
        for event in events {
            end = match event {
                MunitionEvent::Collision { point, target, .. } => {
                    let travelled = (0..3)
                        .map(|i| (point[i] - self.origin[i]).powi(2))
                        .sum::<f32>()
                        .sqrt();
                    // The three venture bolts share this resolver but their
                    // emitter has no measured drag. Keep their straight flight.
                    let in_effect_window = if self.emitter.weapon_type == WEAPON {
                        self.steps as f32 * crate::arena::BOT_TICK_SECONDS >= self.effect_time
                    } else {
                        travelled <= self.speed * self.effect_time
                    };
                    Some(EmpEnd::Collision {
                        position: point,
                        target,
                        in_effect_window,
                    })
                }
                MunitionEvent::OutOfRange { point, reason, .. } => Some(EmpEnd::OutOfRange {
                    position: point,
                    reason,
                }),
                _ => None,
            };
            if end.is_some() {
                break;
            }
        }
        let mut velocity = [0.0; 3];
        if let Some(terminal) = end {
            self.emitter.pose.pos = match terminal {
                EmpEnd::Collision { position, .. }
                | EmpEnd::Expired { position }
                | EmpEnd::OutOfRange { position, .. } => position,
            };
            self.finished = true;
        } else if let Some(snapshot) = self.engine.snapshots().find(|s| s.id == self.id) {
            self.emitter.pose.pos = snapshot.position;
            if self.remaining == Duration::ZERO {
                end = Some(EmpEnd::Expired {
                    position: snapshot.position,
                });
                self.finished = true;
            } else {
                velocity = snapshot.velocity;
            }
        } else {
            self.finished = true;
            return Err(EmpFlightIssue::CollisionQuery);
        }
        self.emitter.pose.velocity = velocity;
        Ok(EmpTick {
            position: self.emitter.pose.pos,
            velocity,
            end,
        })
    }
}

#[derive(Debug)]
pub(crate) enum EmpEffectError {
    Frame(crate::fields::FieldError),
}

pub(crate) struct EmpEffects {
    pub(crate) frames: Vec<ArenaFrame>,
    pub(crate) hits: Vec<CombatHit>,
}

impl EmpProjectile {
    /// A collision may emit a target-only force and an existing damage route.
    /// The room handles expiry separately from physical impacts.
    pub(crate) fn impact(
        &self,
        room: &mut ArenaRoom,
        catalog: &CombatCatalog,
        end: EmpEnd,
        now: Instant,
    ) -> Result<EmpEffects, EmpEffectError> {
        let EmpEnd::Collision {
            position,
            target,
            in_effect_window,
        } = end
        else {
            return Ok(EmpEffects {
                frames: Vec::new(),
                hits: Vec::new(),
            });
        };
        let frames = vec![self.impact_frame(position, target, in_effect_window)?];
        let Some(target) = target else {
            return Ok(EmpEffects { frames, hits: Vec::new() });
        };
        if self.emitter.weapon_type == WEAPON && target.block == 0 {
            let mut effects = EmpEffects { frames, hits: Vec::new() };
            let scale = 1.0 + 2.0 * self.growth();
            area::overlap(room, catalog, &mut effects, self.emitter.owner, position, None,
                if in_effect_window { self.force } else { 0.0 }, scale, now)?;
            return Ok(effects);
        }
        let Ok(hash) = u32::try_from(target.block) else {
            return Ok(EmpEffects { frames, hits: Vec::new() });
        };
        let member = room
            .members
            .iter()
            .find(|(_, member)| member.player.id.get() as u64 == target.player)
            .map(|(ticket, member)| (*ticket, member.snapshot, member.protected_until));
        let robot = member.is_none();
        if let Some((_, _, protected)) = member {
            if protected.is_some_and(|until| now < until) {
                return Ok(EmpEffects { frames, hits: Vec::new() });
            }
        } else if room.bots.actor(target.player).is_some() {
            if room.bots.is_protected(target.player) {
                return Ok(EmpEffects { frames, hits: Vec::new() });
            }
        } else {
            return Ok(EmpEffects { frames, hits: Vec::new() });
        };
        if !hostile(room, self.emitter.owner, target.player, robot, now) {
            return Ok(EmpEffects { frames, hits: Vec::new() });
        }
        let block_type = if let Some((ticket, _, _)) = member {
            room.members
                .get(&ticket)
                .and_then(|m| m.health.get(&hash))
                .map(|b| b.block_type)
        } else {
            room.bots
                .health(target.player)
                .and_then(|h| h.get(&hash))
                .map(|b| b.block_type)
        };
        let Some(block_type) = block_type else {
            return Ok(EmpEffects { frames, hits: Vec::new() });
        };
        let shield = (super::is_shield_block(block_type) || super::is_ult_shield_block(block_type))
            && !room.generator_exposed(target.player, hash, block_type);
        let mut effects = EmpEffects { frames, hits: Vec::new() };
        if shield {
            let break_core = !room.infinite.as_ref().is_some_and(|r| r.phase() == ArenaPhase::Running);
            let action = if self.emitter.weapon_type == venture::WEAPON {
                venture::SHIELD_ACTION
            } else {
                DAMAGE_ACTION
            };
            if let Some(outcome) = room.resolve_physical_hit(
                member.map(|(ticket, _, _)| ticket),
                super::hitscan::HitTarget { target: target.player, block_hash: hash },
                0, action, self.emitter.owner, position, break_core, catalog,
            ) {
                effects.hits.push(CombatHit {
                    outcome, attacker: self.emitter.owner, weapon_type: self.emitter.weapon_type,
                });
                room.reveal_after_damage_at(target.player, now);
            }
        } else if self.emitter.weapon_type == WEAPON {
            let scale = 1.0 + 2.0 * self.growth();
            area::overlap(
                room, catalog, &mut effects, self.emitter.owner, position,
                Some((target.player, hash)), if in_effect_window { self.force } else { 0.0 },
                scale, now,
            )?;
        }
        Ok(effects)
    }

    fn impact_frame(
        &self,
        position: Vec3,
        target: Option<SweepTarget>,
        in_window: bool,
    ) -> Result<ArenaFrame, EmpEffectError> {
        let point = raycast::vector(position);
        let direction = raycast::vector(if self.emitter.weapon_type == WEAPON {
            [0.0, 1.0, 0.0]
        } else {
            self.emitter.direction.map(|v| -v)
        });
        let record = ActionRecord {
            action_type: if in_window && self.emitter.weapon_type == venture::WEAPON {
                b"sfx_340401042".to_vec()
            } else if in_window {
                b"sfx_340401004".to_vec()
            } else {
                b"sfx_340401010".to_vec()
            },
            attacker: self.emitter.owner,
            block_guid: self.emitter.block,
            emit_guid: self.emitter.guid,
            target: target.map_or(0, |t| t.player),
            session: raycast::session(),
            extra_args: raycast::pack(vec![
                ("hit_pos".into(), point.clone()),
                ("skin_type".into(), self.emitter.skin.into()),
            ]),
            data: raycast::pack(vec![
                ("pos".into(), point),
                ("dir".into(), direction),
                ("skin_type".into(), self.emitter.skin.into()),
            ]),
        };
        let body = arena_messages::combat_action(&record).map_err(EmpEffectError::Frame)?;
        Ok(ArenaFrame { to: None, body })
    }
}
