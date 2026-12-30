//! Fixed-step motion for deployed one-block turrets. Narrow phase uses the
//! room's Parry 0.31.1 mesh and module boxes (https://github.com/dimforge/parry).
//! Player vehicles remain client-simulated kinematic collision partners.

use super::{ArenaRoom, IdentityCore, IdentityError, Instant, PlacedItem, PlacedKind};
use crate::arena::volley::{munition_tanks, projectile_scene::module_boxes};
use crate::arena_geometry::ArenaGeometry;
use crate::arena_skills::PlacedSkills;
use crate::client_gameplay::ClientSnapshot;
use parry3d_f64::math::{Pose, Rotation, Vector};
use parry3d_f64::query::{ContactManifold, DefaultQueryDispatcher, PersistentQueryDispatcher};
use parry3d_f64::shape::{Cuboid, Shape};

const HZ: u32 = crate::arena::SCENE_PHYSICS_HZ;
const DT: f64 = 1.0 / HZ as f64;
const INTERVAL: u32 = 3;
// Game1000 mass centre and inertia divided by the observed mass of 40.
// The occupied box spans x=-1..1, y=0..3 and z=-1..2 in ten-unit cells.
const COM: Vector = Vector::new(0.0, 3.0, 5.0);
const OFFSET: Vector = Vector::new(0.0, 12.0, 0.0);
const HALF: Vector = Vector::new(15.0, 20.0, 20.0);
const INV_I: Vector = Vector::new(40.0 / 20666.796875, 40.0 / 9333.464844, 40.0 / 17333.464844);

fn vec3(v: [f32; 3]) -> Vector {
    Vector::from_array(v.map(f64::from))
}

struct Surface<'a> {
    pose: Pose,
    shape: &'a dyn Shape,
    radius: f64,
    velocity: Vector,
    spin: Vector,
}

struct Contact {
    arm: Vector,
    normal: Vector,
    other_velocity: Vector,
    normal_impulse: f64,
    friction: Vector,
}

pub(super) struct Motion {
    center: Vector,
    rotation: Rotation,
    velocity: Vector,
    spin: Vector,
    start_frame: u32,
    elapsed: u64,
    resting: bool,
    touching_vehicle: bool,
}

impl Motion {
    pub(super) fn new(item: &PlacedItem, start_frame: u32) -> Self {
        let q = Rotation::from_array(item.rot.map(f64::from));
        let rotation = if q.length_squared() > 0.0 { q.normalize() } else { Rotation::IDENTITY };
        Self {
            center: vec3(item.pos) + rotation * COM,
            rotation, velocity: Vector::ZERO, spin: Vector::ZERO,
            start_frame, elapsed: 0, resting: false, touching_vehicle: false,
        }
    }

    pub(super) fn pose(&self) -> ClientSnapshot {
        ClientSnapshot {
            frame_cnt: self.start_frame.wrapping_add(self.elapsed as u32),
            pos: (self.center - self.rotation * COM).to_array().map(|v| v as f32),
            rotation: self.rotation.to_array().map(|v| v as f32),
            velocity: self.velocity.to_array().map(|v| v as f32),
            angular_velocity: self.spin.to_array().map(|v| v as f32),
            grounded: 0, in_contact: u8::from(self.touching_vehicle),
        }
    }

    fn inertia(&self, torque: Vector) -> Vector {
        self.rotation * ((self.rotation.conjugate() * torque) * INV_I)
    }

    fn apply(&mut self, arm: Vector, axis: Vector, impulse: f64) {
        self.velocity += axis * impulse;
        self.spin += self.inertia(arm.cross(axis)) * impulse;
    }

    fn effective_mass(&self, arm: Vector, axis: Vector) -> f64 {
        let moment = arm.cross(axis);
        1.0 / (1.0 + moment.dot(self.inertia(moment)))
    }

    fn solve(&mut self, contacts: &mut [Contact]) {
        // Accumulate normal and Coulomb impulses over the contact patch.
        // The friction coefficient remains a private simulation value.
        for _ in 0..10 {
            for c in contacts.iter_mut() {
                let v = self.velocity + self.spin.cross(c.arm) - c.other_velocity;
                let delta = -v.dot(c.normal) * self.effective_mass(c.arm, c.normal);
                let impulse = delta.max(-c.normal_impulse);
                c.normal_impulse += impulse;
                self.apply(c.arm, c.normal, impulse);
                let v = self.velocity + self.spin.cross(c.arm) - c.other_velocity;
                let tangent = v - c.normal * c.normal.dot(v);
                if let Some(axis) = tangent.try_normalize() {
                    let next = (c.friction - tangent * self.effective_mass(c.arm, axis))
                        .clamp_length_max(0.5 * c.normal_impulse);
                    self.apply(c.arm, next - c.friction, 1.0);
                    c.friction = next;
                }
            }
        }
    }

    fn step(&mut self, geometry: &ArenaGeometry, surfaces: &[Surface<'_>]) -> Result<(), IdentityError> {
        // Native free fall: speed before gravity sets the drag for this step.
        let drag = (1.0 - self.velocity.length_squared() / 60_000_000.0).max(0.0);
        self.velocity = (self.velocity - Vector::Y * (300.0 * DT)) * drag;
        // Frames 267248..267256 retain 90% per step. A second airborne
        // segment starts at 6.3 rad/s, consistent with a pre-step cap of 7.
        self.spin = self.spin.clamp_length_max(7.0) * 0.9;
        self.touching_vehicle = false;
        let body = Cuboid::new(HALF);
        // Bound the travel of every corner between collision queries.
        let travel = self.velocity.length() + self.spin.length() * (HALF.length() + OFFSET.length());
        let steps = (travel * DT / 4.0).ceil().max(1.0) as usize;
        let dt = DT / steps as f64;
        let mut supported = false;
        let mut contacts = Vec::new();
        let mut manifolds: Vec<ContactManifold<(), ()>> = Vec::new();
        for _ in 0..steps {
            self.center += self.velocity * dt;
            self.rotation = (Rotation::from_scaled_axis(self.spin * dt) * self.rotation).normalize();
            let pose = Pose::from_parts(self.center + self.rotation * OFFSET, self.rotation);
            let mut correction = Vector::ZERO;
            contacts.clear();
            supported = false;
            let terrain = Surface {
                pose: Pose::IDENTITY, shape: geometry.projectile_mesh(), radius: f64::INFINITY,
                velocity: Vector::ZERO, spin: Vector::ZERO,
            };
            for surface in std::iter::once(&terrain).chain(surfaces) {
                if surface.pose.translation.distance_squared(pose.translation)
                    > (surface.radius + HALF.length() + 0.05).powi(2) {
                    continue;
                }
                manifolds.clear();
                DefaultQueryDispatcher.contact_manifolds(
                    &(surface.pose.inverse() * pose), surface.shape, &body, 0.02,
                    &mut manifolds, &mut None,
                ).map_err(|_| IdentityError::Protocol)?;
                for m in &manifolds {
                    let normal = surface.pose.rotation * m.local_n1;
                    for point in &m.points {
                        if point.dist > 0.02 { continue; }
                        let location = pose * point.local_p2;
                        let depth = (-point.dist - correction.dot(normal)).max(0.0);
                        correction += normal * depth;
                        supported |= normal.y > 0.6;
                        self.touching_vehicle |= surface.radius.is_finite() && surface.velocity != Vector::ZERO;
                        contacts.push(Contact {
                            arm: location - self.center, normal,
                            other_velocity: surface.velocity
                                + surface.spin.cross(location - surface.pose.translation),
                            normal_impulse: 0.0, friction: Vector::ZERO,
                        });
                    }
                }
            }
            self.center += correction;
            self.solve(&mut contacts);
        }
        self.resting = supported && self.velocity.length() < 0.12 && self.spin.length() < 0.012;
        if self.resting {
            self.velocity = Vector::ZERO;
            self.spin = Vector::ZERO;
        }
        Ok(())
    }
}

impl Motion {
    fn frame_at(item: &PlacedItem, now: Instant) -> u64 {
        (now.saturating_duration_since(item.created).as_secs_f64() * f64::from(HZ)).floor() as u64
    }

    fn advance(
        &mut self, item: &mut PlacedItem, now: Instant, geometry: &ArenaGeometry,
        surfaces: &[Surface<'_>],
    ) -> Result<Option<Vec<u8>>, IdentityError> {
        let end = Self::frame_at(item, now);
        let mut publish = false;
        while self.elapsed < end {
            self.elapsed += 1;
            // The first moving sample at frame 3 is one gravity step below
            // spawn. Frame 6 contains four steps in four separate traces.
            if self.elapsed <= 2 { continue; }
            let asleep = self.resting;
            self.step(geometry, surfaces)?;
            publish |= asleep != self.resting
                || (!self.resting && self.elapsed % u64::from(INTERVAL) == 0);
        }
        let pose = self.pose();
        item.pos = pose.pos;
        item.rot = pose.rotation;
        Ok(publish.then(|| crate::arena_messages::physics_interval(item.guid, &pose, INTERVAL as u8)))
    }
}

impl IdentityCore {
    pub(super) fn tick_projection_motion(&mut self, now: Instant) -> Result<(), IdentityError> {
        let mut updates = Vec::new();
        for (&id, items) in &mut self.skill_placements {
            let Some(room) = self.rooms.get(id) else { continue };
            let Some(geometry) = room.geometry.as_deref() else { continue };
            if !items.iter().any(|item| self.projection_schedule.guns.get(&(id, item.guid))
                .is_some_and(|gun| Motion::frame_at(item, now) > gun.motion.elapsed)) {
                continue;
            }
            let tanks = munition_tanks(room);
            let modules = module_boxes(room, &tanks);
            let mut surfaces = scene_cells(room, items);
            let mut vehicles = std::collections::BTreeMap::new();
            for tank in &tanks {
                let state = room.members.values().find(|m| m.player.id.get() as u64 == tank.player)
                    .map(|m| m.snapshot).or_else(|| room.bots.actor(tank.player).map(|actor| actor.snapshot()));
                if let Some(snapshot) = state {
                    vehicles.insert(tank.player, snapshot);
                }
            }
            for module in &modules {
                let snapshot = vehicles[&module.target.player];
                let spin = vec3(snapshot.angular_velocity);
                let velocity = vec3(snapshot.velocity)
                    + spin.cross(module.pose.translation - vec3(snapshot.pos));
                surfaces.push(Surface {
                    pose: module.pose, shape: &module.shape, radius: module.bound,
                    velocity, spin,
                });
            }
            let mut removed = Vec::new();
            for item in items.projections_mut() {
                let Some(gun) = self.projection_schedule.guns.get_mut(&(id, item.guid)) else { continue };
                let body = gun.motion.advance(item, now, geometry, &surfaces)?;
                if item.pos[1] < geometry.known_bounds().min[1] - 2.0 * HALF.length() as f32 {
                    removed.push(item.guid);
                } else if let Some(body) = body {
                    updates.push((id, body));
                }
            }
            for guid in removed {
                if let Some(item) = items.remove(guid) {
                    updates.extend(item.removal_frames().into_iter().map(|body| (id, body)));
                }
            }
        }
        for (id, body) in updates {
            self.broadcast_room(id, body, None)?;
        }
        Ok(())
    }
}

fn scene_cells(room: &ArenaRoom, items: &PlacedSkills) -> Vec<Surface<'static>> {
    items.iter().filter_map(|item| {
        let PlacedKind::BuildBlock { block_type } = item.kind else { return None };
        let (pose, shape) = crate::arena_builder_visibility::builder_shape(
            room.map_scene_id(), block_type, item.pos, item.rot,
        )?;
        Some(Surface {
            pose, shape, radius: shape.compute_local_bounding_sphere().radius,
            velocity: Vector::ZERO, spin: Vector::ZERO,
        })
    }).collect()
}


