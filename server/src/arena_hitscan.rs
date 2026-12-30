//! Private-server ray hits against live occupied module cells.

use crate::arena::combat::{BlockHealth, CombatCatalog};
use crate::arena::volley::{BLOCK_SIZE, block_world_position};
use crate::arena::{ArenaRoom, HitOutcome, Participation};
use crate::arena_geometry::RaySample;
use crate::munitions_scene::TankColliders;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HitTarget {
    pub target: u64,
    pub block_hash: u32,
}

pub(super) struct SettledHit {
    pub target: HitTarget,
    pub outcome: HitOutcome,
}

type RayDiagnostic = (&'static str, String);

/// Match the equipment-centre limit used by auto-hit reports. A missing
/// collision map is reported separately from an actual obstruction.
pub(crate) fn auto_gun_path(
    room: &ArenaRoom,
    origin: [f32; 3],
    target_center: [f32; 3],
    range: f32,
) -> Result<Option<RayDiagnostic>, RayDiagnostic> {
    let mut note = None;
    let delta = [
        target_center[0] - origin[0],
        target_center[1] - origin[1],
        target_center[2] - origin[2],
    ];
    let distance = delta.iter().map(|value| value * value).sum::<f32>().sqrt();
    if !distance.is_finite() || distance <= 1e-4 {
        return Err((
            "auto-gun target position is degenerate",
            format!("distance {distance}"),
        ));
    }
    if distance > range {
        return Err((
            "auto-gun target is outside recovered range",
            format!("distance {distance:.2} > max_distance {range:.2}"),
        ));
    }
    if let Some(geometry) = room.geometry.as_deref() {
        match geometry.raycast(origin, delta, distance) {
            crate::arena_geometry::RaySample::Hit {
                distance: wall_distance,
                ..
            } if wall_distance + 0.05 < distance => {
                return Err((
                    "scene geometry blocks the auto-gun ray",
                    format!(
                        "wall {wall_distance:.2} < target {distance:.2}"
                    ),
                ));
            }
            crate::arena_geometry::RaySample::OutsideDomain => {
                note = Some((
                    "scene geometry outside domain; occlusion check skipped",
                    format!("origin {origin:?} target {target_center:?}"),
                ));
            }
            crate::arena_geometry::RaySample::Hit { .. }
            | crate::arena_geometry::RaySample::Clear => {}
        }
    } else {
        note = Some((
            "room has no scene geometry; occlusion check skipped",
            format!("origin {origin:?} target {target_center:?}"),
        ));
    }
    Ok(note)
}

fn normalized(direction: [f32; 3]) -> Option<[f32; 3]> {
    let length = direction
        .iter()
        .map(|value| value * value)
        .sum::<f32>()
        .sqrt();
    if !length.is_finite() || length < 1e-4 {
        return None;
    }
    Some(direction.map(|value| value / length))
}

fn ray_distance(
    room: &ArenaRoom,
    muzzle: [f32; 3],
    direction: [f32; 3],
    max_distance: f32,
) -> Option<f32> {
    if !max_distance.is_finite() || max_distance <= 0.0 {
        return None;
    }
    let geometry = room.geometry.as_deref()?;
    match geometry.raycast(muzzle, direction, max_distance) {
        RaySample::Hit { distance, .. } if distance.is_finite() && distance >= 0.0 => {
            Some(distance.min(max_distance))
        }
        RaySample::Clear => Some(max_distance),
        RaySample::Hit { .. } | RaySample::OutsideDomain => None,
    }
}

fn is_alive(room: &ArenaRoom, guid: u64) -> bool {
    room.combat_alive.get(&guid) != Some(&false)
        && room
            .infinite
            .as_ref()
            .and_then(|rules| rules.competitor(guid))
            .is_none_or(|entry| entry.alive)
}

pub(crate) fn is_enemy(room: &ArenaRoom, shooter: u64, target: u64) -> bool {
    if shooter == target || !room.hostile_action_allowed(shooter, target) {
        return false;
    }
    let shooter_team = room.combat_teams.get(&shooter).copied();
    let target_team = room.combat_teams.get(&target).copied();
    !(shooter_team.is_some() && shooter_team == target_team)
}

/// Client-reported shield and tank hits share the same hostile-target check.
pub(crate) fn targetable_enemy(room: &ArenaRoom, shooter: u64, target: u64) -> bool {
    is_alive(room, target) && is_enemy(room, shooter, target)
}

pub(super) fn consider_tank(
    best: &mut Option<(f32, HitTarget)>,
    guid: u64,
    snapshot: crate::client_gameplay::ClientSnapshot,
    health: &std::collections::BTreeMap<u32, BlockHealth>,
    plan: &crate::trial_messages::BlueprintData,
    rotary: Option<&crate::identity::identity_rotary::RotaryVehicle>,
    muzzle: [f32; 3],
    direction: [f32; 3],
    max_distance: f32,
) {
    let rotations: std::collections::BTreeMap<_, _> = plan.plan.iter()
        .map(|part| (part.id, part.rotation)).collect();
    let mut shapes = std::collections::BTreeMap::new();
    for (&hash, block) in health {
        if block.hp == 0 {
            continue;
        }
        let grid = crate::arena::combat::decode_grid_position_key(hash);
        let pose = rotary.and_then(|state| state.local_pose(grid));
        let center = if let Some((position, _)) = pose {
            crate::arena::volley::local_world_position(snapshot, position.map(|v| v * BLOCK_SIZE))
        } else {
            block_world_position(snapshot, hash)
        };
        let rotation = rotations.get(&block.block_guid).copied().unwrap_or(0);
        let parts = shapes.entry((block.block_type, rotation)).or_insert_with(|| {
            crate::arena::attachment::occupied_boxes(block.block_type, rotation)
                .unwrap_or_else(|| vec![([0.0; 3], [0.5; 3])])
        });
        let reach = best.map_or(max_distance, |(distance, _)| distance);
        if let Some(distance) = crate::arena::volley::projectile_scene::module_ray_distance(
            muzzle, direction, reach, center, snapshot.rotation, pose.map(|(_, delta)| delta), parts,
        ) && best.is_none_or(|(old, _)| distance < old) {
            *best = Some((distance, HitTarget { target: guid, block_hash: hash }));
        }
    }
}

fn consider_block(
    best: &mut Option<(f32, HitTarget)>,
    target: HitTarget,
    center: [f32; 3],
    muzzle: [f32; 3],
    direction: [f32; 3],
    max_distance: f32,
) {
    let offset: [f32; 3] = std::array::from_fn(|axis| center[axis] - muzzle[axis]);
    let projection = (0..3)
        .map(|axis| offset[axis] * direction[axis])
        .sum::<f32>();
    // Computing the length and the dot product separately can round the same
    // segment endpoint to adjacent values. Keep that endpoint in the query.
    let endpoint_tolerance = max_distance * (2.0 * f32::EPSILON);
    if !projection.is_finite() || projection < 0.0 || projection > max_distance + endpoint_tolerance {
        return;
    }
    let projection = projection.min(max_distance);
    let closest = direction.map(|value| value * projection);
    let distance_sq = (0..3)
        .map(|axis| (offset[axis] - closest[axis]).powi(2))
        .sum::<f32>();
    if !distance_sq.is_finite() || distance_sq > (BLOCK_SIZE * 0.5).powi(2) {
        return;
    }
    if best.is_none_or(|(distance, _)| projection < distance) {
        *best = Some((projection, target));
    }
}

/// The scene mesh truncates the ray before it can reach a module behind cover.
pub(crate) fn find_target(
    room: &ArenaRoom,
    shooter: u64,
    muzzle: [f32; 3],
    direction: [f32; 3],
    max_distance: f32,
) -> Option<HitTarget> {
    find_contact(room, shooter, muzzle, direction, max_distance).map(|(hit, _)| hit)
}

pub(crate) fn find_contact(
    room: &ArenaRoom,
    shooter: u64,
    muzzle: [f32; 3],
    direction: [f32; 3],
    max_distance: f32,
) -> Option<(HitTarget, [f32; 3])> {
    let direction = normalized(direction)?;
    let distance = ray_distance(room, muzzle, direction, max_distance)?;
    let mut best = None;
    for (ticket, member) in &room.members {
        let guid = member.player.id.get() as u64;
        if !member.entered
            || member.dismantled
            || member.participation != Participation::Combat
            || !is_alive(room, guid)
            || !is_enemy(room, shooter, guid)
            || member
                .protected_until
                .is_some_and(|until| std::time::Instant::now() < until)
        {
            continue;
        }
        consider_tank(
            &mut best,
            guid,
            member.snapshot,
            &member.health,
            &member.plan,
            room.rotary.get(ticket),
            muzzle,
            direction,
            distance,
        );
    }
    for guid in room.bots.guids() {
        let Some(actor) = room.bots.actor(guid) else {
            continue;
        };
        let Some(health) = room.bots.health(guid) else {
            continue;
        };
        if !actor.is_alive()
            || !is_alive(room, guid)
            || !is_enemy(room, shooter, guid)
            || room.bots.is_protected(guid)
        {
            continue;
        }
        consider_tank(
            &mut best,
            guid,
            actor.snapshot(),
            health,
            actor.blueprint(),
            None,
            muzzle,
            direction,
            distance,
        );
    }
    best.map(|(reach, target)| {
        (target, std::array::from_fn(|i| muzzle[i] + direction[i] * reach))
    })
}

/// Nearest enemy block along a client-reported segment, without truncating at
/// scene geometry. Identity uses this to verify that the named block is the
/// first tank body the projectile met; the scene test is applied separately
/// from the same origin.
pub(crate) fn first_block_along(
    room: &ArenaRoom,
    shooter: u64,
    origin: [f32; 3],
    endpoint: [f32; 3],
    max_distance: f32,
) -> Option<HitTarget> {
    first_block_along_with_controlled_vehicles(room, shooter, origin, endpoint, max_distance, &[])
}

pub(crate) fn first_block_along_with_controlled_vehicles(
    room: &ArenaRoom,
    shooter: u64,
    origin: [f32; 3],
    endpoint: [f32; 3],
    max_distance: f32,
    controlled: &[TankColliders],
) -> Option<HitTarget> {
    let delta: [f32; 3] = std::array::from_fn(|axis| endpoint[axis] - origin[axis]);
    let segment = delta.iter().map(|value| value * value).sum::<f32>().sqrt();
    let direction = normalized(delta)?;
    let reach = if max_distance.is_finite() && max_distance > 0.0 {
        segment.min(max_distance)
    } else {
        segment
    };
    let mut best = None;
    for (ticket, member) in &room.members {
        let guid = member.player.id.get() as u64;
        if !member.entered
            || member.dismantled
            || member.participation != Participation::Combat
            || !is_alive(room, guid)
            || !is_enemy(room, shooter, guid)
            || member
                .protected_until
                .is_some_and(|until| std::time::Instant::now() < until)
        {
            continue;
        }
        consider_tank(
            &mut best,
            guid,
            member.snapshot,
            &member.health,
            &member.plan,
            room.rotary.get(ticket),
            origin,
            direction,
            reach,
        );
    }
    for guid in room.bots.guids() {
        let Some(actor) = room.bots.actor(guid) else {
            continue;
        };
        let Some(health) = room.bots.health(guid) else {
            continue;
        };
        if !actor.is_alive()
            || !is_alive(room, guid)
            || !is_enemy(room, shooter, guid)
            || room.bots.is_protected(guid)
        {
            continue;
        }
        consider_tank(
            &mut best,
            guid,
            actor.snapshot(),
            health,
            actor.blueprint(),
            None,
            origin,
            direction,
            reach,
        );
    }
    for tank in controlled.iter().filter(|tank| tank.player != shooter) {
        for block in &tank.blocks {
            if let Ok(block_hash) = u32::try_from(block.block) {
                consider_block(
                    &mut best,
                    HitTarget {
                        target: tank.player,
                        block_hash,
                    },
                    block.center,
                    origin,
                    direction,
                    reach,
                );
            }
        }
    }
    best.map(|(_, target)| target)
}

/// Runs one server-owned ray hit through the room's normal HP and feedback
/// path.
#[allow(clippy::too_many_arguments)]
pub(super) fn fire(
    room: &mut ArenaRoom,
    shooter: u64,
    muzzle: [f32; 3],
    direction: [f32; 3],
    max_distance: f32,
    damage: u16,
    action_type: &[u8],
    break_core: bool,
    catalog: &CombatCatalog,
) -> Option<SettledHit> {
    let target = find_target(room, shooter, muzzle, direction, max_distance)?;
    let ticket = room
        .members
        .iter()
        .find(|(_, member)| member.player.id.get() as u64 == target.target)
        .map(|(ticket, _)| *ticket);
    let outcome = room.resolve_physical_hit(
        ticket, target, damage, action_type, shooter, muzzle, break_core, catalog,
    )?;
    room.reveal_after_damage(target.target);
    Some(SettledHit { target, outcome })
}


