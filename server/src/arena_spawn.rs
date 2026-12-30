//! Server-side spawn separation for vehicles that share a scene entrance.
use super::{ArenaRoom, MemberId};
use crate::arena_geometry::{
    BotGeometryBody, CapsuleBody, CollisionBounds, MotionOptions, MovingTankBody,
    blueprint_collision_bounds,
};
use crate::client_gameplay::ClientSnapshot;

impl ArenaRoom {
    /// Reuse the entrance when free. Another vehicle may already have settled
    /// several units below the original spawn, so compare horizontal bounds.
    pub(crate) fn creative_entry(&self, ticket: MemberId) -> Option<ClientSnapshot> {
        let member = self.members.get(&ticket)?;
        if !self.is_creative() || member.entered {
            return None;
        }
        let mut initial = self.world.initial_snapshot();
        let bounds = blueprint_collision_bounds(&member.plan, initial.rotation);
        let mut occupied = Vec::new();
        for (key, other) in &self.members {
            if key == &ticket || (!other.ready && !other.entered) || other.dismantled {
                continue;
            }
            occupied.push(MovingTankBody {
                position: other.snapshot.pos,
                bounds: self.member_collision_bounds(key)?,
            });
        }
        for guid in self.bots.guids() {
            let Some(actor) = self.bots.actor(guid).filter(|actor| actor.is_alive()) else { continue };
            let pose = actor.snapshot();
            occupied.push(MovingTankBody {
                position: pose.pos,
                bounds: blueprint_collision_bounds(actor.blueprint(), pose.rotation),
            });
        }
        // Allow extra space for leg travel and body parts outside their anchor.
        let candidate = MovingTankBody { position: initial.pos, bounds };
        if !occupied.iter().any(|other| hunt_spawn_overlaps(candidate, *other, 20.0)) {
            return None;
        }
        let geometry = self.geometry.as_deref()?;
        let ground = geometry.upward_surface_under(initial.pos, 0.5)?;
        let clearance = (bounds.half_extents[1] - bounds.center[1] + 2.0)
            .max(crate::world::TANK_REST_CLEARANCE);
        initial.pos[1] = ground + clearance;
        for cell in super::volley::grenade::projectile_cells(self, None) {
            let aabb = cell.shape.compute_aabb(&cell.pose);
            let center = aabb.center().to_array().map(|v| v as f32);
            let half = aabb.half_extents().to_array().map(|v| v as f32);
            if center[1] + half[1] > ground
                && center[1] - half[1] < initial.pos[1] + bounds.center[1] + bounds.half_extents[1]
            {
                occupied.push(MovingTankBody {
                    position: center,
                    bounds: CollisionBounds { center: [0.0; 3], half_extents: half },
                });
            }
        }
        let mut padded = bounds;
        padded.half_extents[0] += 20.0;
        padded.half_extents[2] += 20.0;
        let offsets = [
            [100.0, 0.0, 0.0], [-100.0, 0.0, 0.0],
            [0.0, 0.0, 100.0], [0.0, 0.0, -100.0],
            [100.0, 0.0, 100.0], [-100.0, 0.0, 100.0],
            [100.0, 0.0, -100.0], [-100.0, 0.0, -100.0],
        ];
        choose_hunt_spawn(Some(geometry), initial, padded, &occupied, &offsets, 0,
            BotGeometryBody {
                capsule: CapsuleBody { radius: 5.0, half_height: 2.0, center_offset_y: 0.0 },
                motion: MotionOptions {
                    dt: super::BOT_TICK_SECONDS, vertical_displacement: 0.0,
                    ground_probe: 5.0, skin: 0.5, min_ground_normal_y: 0.5,
                },
            },
        )
    }
}

/// Conservative planar overlap for two occupied grid envelopes. 612 robots
/// can settle to different ground heights, so vertical separation at entry is
/// not sufficient to keep their hulls apart.
pub(super) fn hunt_spawn_overlaps(
    a: crate::arena_geometry::MovingTankBody,
    b: crate::arena_geometry::MovingTankBody,
    margin: f32,
) -> bool {
    [0, 2].into_iter().all(|axis| {
        let separation =
            (a.position[axis] + a.bounds.center[axis] - b.position[axis] - b.bounds.center[axis])
                .abs();
        separation < a.bounds.half_extents[axis] + b.bounds.half_extents[axis] + margin
    })
}

/// Choose a private 612 robot pose derived from the existing entrance offsets.
/// Five support rays and horizontal line samples use the room's own exported
/// model triangles; they do not claim to reconstruct native collision shapes.
pub(crate) fn choose_hunt_spawn(
    geometry: Option<&crate::arena_geometry::ArenaGeometry>,
    initial: crate::client_gameplay::ClientSnapshot,
    bounds: crate::arena_geometry::CollisionBounds,
    occupied: &[crate::arena_geometry::MovingTankBody],
    offsets: &[[f32; 3]],
    preferred: usize,
    motion: crate::arena_geometry::BotGeometryBody,
) -> Option<crate::client_gameplay::ClientSnapshot> {
    let geometry = geometry?;
    if offsets.is_empty()
        || !bounds
            .center
            .iter()
            .chain(bounds.half_extents.iter())
            .all(|v| v.is_finite())
        || bounds.half_extents.iter().any(|v| *v <= 0.0)
    {
        return None;
    }
    let known = geometry.known_bounds();
    let skin = motion.motion.skin.max(0.0);
    for ring in 1..=32 {
        for index in 0..offsets.len() {
            let offset = offsets[(preferred + index) % offsets.len()];
            let mut proposed = initial;
            proposed.pos[0] += offset[0] * ring as f32;
            proposed.pos[2] += offset[2] * ring as f32;
            let candidate = crate::arena_geometry::MovingTankBody {
                position: proposed.pos,
                bounds,
            };
            if occupied
                .iter()
                .any(|other| hunt_spawn_overlaps(candidate, *other, skin))
            {
                continue;
            }
            let low = std::array::from_fn::<_, 3, _>(|axis| {
                proposed.pos[axis] + bounds.center[axis] - bounds.half_extents[axis]
            });
            let high = std::array::from_fn::<_, 3, _>(|axis| {
                proposed.pos[axis] + bounds.center[axis] + bounds.half_extents[axis]
            });
            if (0..3).any(|axis| low[axis] < known.min[axis] || high[axis] > known.max[axis]) {
                continue;
            }
            let corners = [
                [low[0] + skin, low[2] + skin],
                [high[0] - skin, low[2] + skin],
                [high[0] - skin, high[2] - skin],
                [low[0] + skin, high[2] - skin],
            ];
            let center = [
                proposed.pos[0] + bounds.center[0],
                proposed.pos[2] + bounds.center[2],
            ];
            if corners.iter().chain(std::iter::once(&center)).any(|point| {
                geometry
                    .ground_under([point[0], high[1], point[1]])
                    .is_none_or(|ground| {
                        ground + skin >= low[1]
                            || low[1] - ground > crate::world::SPAWN_SNAP_DISTANCE
                    })
            }) {
                continue;
            }
            let unobstructed = [low[1] + skin, (low[1] + high[1]) * 0.5, high[1] - skin]
                .into_iter()
                .all(|height| {
                    [(0, 1), (1, 2), (2, 3), (3, 0), (0, 2), (1, 3)]
                        .into_iter()
                        .all(|(a, b)| {
                            geometry.line_of_sight(
                                [corners[a][0], height, corners[a][1]],
                                [corners[b][0], height, corners[b][1]],
                            ) == Some(true)
                        })
                });
            if !unobstructed {
                continue;
            }
            let accepted =
                match geometry.resolve_motion(motion.capsule, &initial, &proposed, motion.motion) {
                    Ok(Some(accepted)) => accepted,
                    Ok(None) => continue,
                    Err(error) => {
                        eprintln!("612 bot spawn geometry query failed: {error}");
                        return None;
                    }
                };
            if (0..3).all(|axis| (accepted.pos[axis] - proposed.pos[axis]).abs() < 0.01) {
                return Some(proposed);
            }
        }
    }
    None
}
