//! Native launch data for accepted autonomous-robot special-weapon shots.
//!
//! Use the final actor pose and the planned block centre. The original muzzle
//! socket transform is not recovered, so none is invented. This module creates
//! only Game1042/110 and launch metadata. The identity layer routes the result
//! to the existing special flight and must suppress the generic Game1020 and
//! generic projectile damage paths for the same accepted shot.
//!
//! Mine aiming is a private-server prediction. Ground candidates come from the
//! room's Parry geometry. Candidate trajectories are checked by the same
//! `MinePlacement` and owner-excluding `SceneSweep` used for real mine flight;
//! an unreachable target is replaced by a nearer verified ground contact.

use std::time::Duration;

use crate::arena::combat::{
    CombatCatalog, EquipmentControl, EquippedWeapon, balloon_bomb, emp_trap, grid_position_key,
    mines, quantum, shock, skill_emitter::SkillEmitter,
};
use crate::arena::volley;
use crate::arena_bots::{BotActor, BotFireIntent};
use crate::arena_geometry::ArenaGeometry;
use crate::arena_messages::{self, EmitterCreate};
use crate::arena_mine_placement::{
    MinePlacement, MinePlacementEnd, MinePlacementError, mine_placement_spec,
};
use crate::client_gameplay::ClientSnapshot;
use crate::munitions::{MunitionOrigin, SceneSweep};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BotSkillFamily {
    Quantum,
    Shock,
    Flash,
    Detector,
    Balloon,
    Guide,
    AirDefence,
    Mine,
    Emp,
    VentureEmp,
}

pub(crate) struct BotSkillLaunch {
    pub(crate) mine_shot: Option<volley::LauncherShot>,
    pub(crate) family: BotSkillFamily,
    pub(crate) block_type: u32,
    pub(crate) block_hash: u32,
    pub(crate) emitter: SkillEmitter,
    pub(crate) frames: [Vec<u8>; 2],
}

#[derive(Debug)]
pub(crate) enum BotSkillError {
    WrongActor,
    MissingBlock,
    WeaponMismatch,
    InvalidBlockPosition,
    InvalidAim,
    MissingEmitter,
    InvalidSpeed,
    SceneUnknown,
    SceneBlocked,
    MissingMineScene,
    MineNoLanding,
    MineFlight(MinePlacementError),
    Encode(crate::fields::FieldError),
}

/// Classify the equipped physical block and its resolved autonomous weapon.
pub(crate) fn classify(block_type: u32, weapon: &EquippedWeapon) -> Option<BotSkillFamily> {
    match weapon.config.skill_type.as_deref() {
        Some("skill_black_hole") if quantum::manages(weapon.weapon_type_id) => {
            Some(BotSkillFamily::Quantum)
        }
        Some("skill_shock_bomb") if shock::manages(weapon.weapon_type_id) => {
            Some(BotSkillFamily::Shock)
        }
        Some("skill_flash_bomb")
            if crate::identity::identity_flash::manages(weapon.weapon_type_id) =>
        {
            Some(BotSkillFamily::Flash)
        }
        Some("skill_detector")
            if crate::identity_detector_flight::manages(weapon.weapon_type_id) =>
        {
            Some(BotSkillFamily::Detector)
        }
        Some("skill_gracity_bomb" | "skill_gravity_bomb")
            if balloon_bomb::manages(block_type, weapon.weapon_type_id) =>
        {
            Some(BotSkillFamily::Balloon)
        }
        Some("skill_guide_missile")
            if crate::identity::identity_guide_3604010::manages(
                block_type,
                weapon.weapon_type_id,
            ) =>
        {
            Some(BotSkillFamily::Guide)
        }
        Some("skill_air_defense_artillery")
            if crate::identity::identity_airdefence::manages(
                block_type,
                weapon.weapon_type_id,
            ) =>
        {
            Some(BotSkillFamily::AirDefence)
        }
        Some("skill_minelayer") if mines::manages(weapon.weapon_type_id) => {
            Some(BotSkillFamily::Mine)
        }
        Some("skill_emp_trap")
            if emp_trap::venture::manages(block_type, weapon.weapon_type_id) =>
        {
            Some(BotSkillFamily::VentureEmp)
        }
        Some("skill_emp_trap") if emp_trap::manages(block_type, weapon.weapon_type_id) => {
            Some(BotSkillFamily::Emp)
        }
        _ => None,
    }
}

fn unit(direction: [f32; 3]) -> Option<[f32; 3]> {
    let length = direction
        .iter()
        .map(|value| value * value)
        .sum::<f32>()
        .sqrt();
    (length.is_finite() && length > 1e-4).then(|| direction.map(|value| value / length))
}

/// Test candidate ground points along the horizontal intent. The simulation
/// reports actual contacts, never a fabricated target hit or landing point.
fn mine_direction(
    geometry: &ArenaGeometry,
    scene: &dyn SceneSweep,
    block_type: u32,
    origin: MunitionOrigin,
    muzzle: [f32; 3],
    aim: [f32; 3],
    aim_distance: f32,
) -> Result<[f32; 3], BotSkillError> {
    let spec = mine_placement_spec(block_type).ok_or(BotSkillError::WeaponMismatch)?;
    let dx = aim[0] - muzzle[0];
    let dz = aim[2] - muzzle[2];
    let horizontal = dx.hypot(dz);
    if !horizontal.is_finite() || !aim_distance.is_finite() || aim_distance <= 0.0 {
        return Err(BotSkillError::InvalidAim);
    }
    let heading = if horizontal > 1e-4 {
        [dx / horizontal, dz / horizontal]
    } else {
        [0.0, 0.0]
    };
    let bounds = geometry.known_bounds();
    let probe_y = muzzle[1].max(aim[1]).min(bounds.max[1]);
    let drop = (muzzle[1] - bounds.min[1]).max(0.0);
    let tick = crate::arena::BOT_TICK_SECONDS;
    // At step n displacement is launch_velocity * travel + vertical_fall.
    // Advance both coefficients in the same order as MortarArc, once per aim.
    let retain = 1.0 - spec.drag * tick;
    let (mut speed_factor, mut fall_speed) = (1.0, 0.0);
    let (mut travel, mut fall) = (0.0, 0.0);
    let mut samples = Vec::new();
    loop {
        speed_factor *= retain;
        fall_speed = (fall_speed - spec.gravity * tick) * retain;
        travel += speed_factor * tick;
        fall += fall_speed * tick;
        samples.push((travel, fall));
        if spec.speed * travel + fall < -drop
            || (spec.lifetime > 0.0 && samples.len() as f32 * tick >= spec.lifetime)
        {
            break;
        }
    }
    let max_ticks = samples.len();
    let horizon = max_ticks as f32 * tick;
    let maximum = horizontal.min(aim_distance);
    let divisions = (maximum / (volley::BLOCK_SIZE * 0.5)).ceil().max(1.0) as usize;
    let tolerance = volley::BLOCK_SIZE * 0.5;

    for index in 0..=divisions {
        let distance = maximum * (1.0 - index as f32 / divisions as f32);
        let x = muzzle[0] + heading[0] * distance;
        let z = muzzle[2] + heading[1] * distance;
        let Some(y) = geometry.ground_under([x, probe_y, z]) else {
            continue;
        };
        let point = [x, y, z];
        let delta = std::array::from_fn::<_, 3, _>(|axis| point[axis] - muzzle[axis]);
        let required = |steps: usize| {
            let (time, fall) = samples[steps - 1];
            [
                delta[0] / time,
                (delta[1] - fall) / time,
                delta[2] / time,
            ]
        };
        let mut first_reachable = None;
        let mut last_reachable = None;
        let mut closest = None;
        for steps in 1..=max_ticks {
            let velocity = required(steps);
            let magnitude = velocity
                .iter()
                .map(|value| value * value)
                .sum::<f32>()
                .sqrt();
            if !magnitude.is_finite() {
                continue;
            }
            if magnitude <= spec.speed {
                first_reachable.get_or_insert(steps);
                last_reachable = Some(steps);
            }
            let error = (magnitude - spec.speed).abs();
            if closest.is_none_or(|(old_error, _)| error < old_error) {
                closest = Some((error, steps));
            }
        }
        let candidates = [
            first_reachable,
            last_reachable,
            closest.map(|(_, steps)| steps),
        ];
        for (slot, steps) in candidates.into_iter().enumerate() {
            let Some(steps) = steps else {
                continue;
            };
            if candidates[..slot].contains(&Some(steps)) {
                continue;
            }
            let Some(direction) = unit(required(steps)) else {
                continue;
            };
            let mut probe = MinePlacement::new(block_type, origin, muzzle, direction)
                .map_err(BotSkillError::MineFlight)?;
            let terminal = probe.advance(Duration::from_secs_f32(horizon), scene);
            if let Some(MinePlacementEnd::Landed { position, .. }) = terminal.end {
                let error = (0..3)
                    .map(|axis| (position[axis] - point[axis]).powi(2))
                    .sum::<f32>()
                    .sqrt();
                if error <= tolerance {
                    return Ok(direction);
                }
            }
        }
    }
    Err(BotSkillError::MineNoLanding)
}

/// Build the original emitter/create frames for an accepted robot shot.
/// `mine_scene` must share the room geometry and exclude this actor only.
pub(crate) fn prepare(
    catalog: &CombatCatalog,
    actor: &BotActor,
    intent: BotFireIntent,
    weapon: &EquippedWeapon,
    geometry: &ArenaGeometry,
    mine_scene: Option<&dyn SceneSweep>,
) -> Result<Option<BotSkillLaunch>, BotSkillError> {
    if actor.guid() != intent.tank_guid || !actor.is_alive() || intent.target_guid == actor.guid() {
        return Err(BotSkillError::WrongActor);
    }
    let block = actor
        .blueprint()
        .plan
        .iter()
        .find(|block| block.id == intent.block_guid)
        .ok_or(BotSkillError::MissingBlock)?;
    let Some(family) = classify(block.block_type, weapon) else {
        return Ok(None);
    };
    let resolved = catalog
        .weapon(
            crate::blueprints::garage_mode(actor.blueprint().id),
            block,
            EquipmentControl::AutonomousRobot,
        )
        .ok_or(BotSkillError::WeaponMismatch)?;
    if weapon.block_guid != block.id || weapon.weapon_type_id != resolved.weapon_type_id {
        return Err(BotSkillError::WeaponMismatch);
    }
    let grid = <[i16; 3]>::try_from(block.position.as_slice())
        .map(grid_position_key)
        .map_err(|_| BotSkillError::InvalidBlockPosition)?;
    let snapshot = actor.snapshot();
    let position = volley::block_world_position(snapshot, grid);
    let aim = [intent.aim_point.x, intent.aim_point.y, intent.aim_point.z];
    if !position
        .iter()
        .chain(aim.iter())
        .all(|value| value.is_finite())
    {
        return Err(BotSkillError::InvalidAim);
    }
    let action_id = catalog
        .emitter_action_id_for(&weapon.config)
        .ok_or(BotSkillError::MissingEmitter)?;
    let action = catalog
        .actions
        .get(action_id)
        .ok_or(BotSkillError::MissingEmitter)?;
    if action.get("template").and_then(serde_json::Value::as_str) != Some("emit")
        || (action
            .get("client_perform")
            .and_then(serde_json::Value::as_u64)
            != Some(0)
            && !matches!(
                family,
                BotSkillFamily::Balloon | BotSkillFamily::AirDefence
            ))
    {
        return Err(BotSkillError::MissingEmitter);
    }
    let speed = action
        .get("force")
        .and_then(serde_json::Value::as_f64)
        .map(|force| force as f32 * volley::BLOCK_SIZE)
        .filter(|speed| speed.is_finite() && *speed > 0.0)
        .ok_or(BotSkillError::InvalidSpeed)?;
    let direction = if family == BotSkillFamily::Mine {
        let scene = mine_scene.ok_or(BotSkillError::MissingMineScene)?;
        let spec = mine_placement_spec(block.block_type).ok_or(BotSkillError::WeaponMismatch)?;
        if speed != spec.speed {
            return Err(BotSkillError::InvalidSpeed);
        }
        let distance = weapon
            .config
            .max_distance
            .map(|value| value * crate::arena::volley::BLOCK_SIZE)
            .ok_or(BotSkillError::InvalidAim)?;
        // Team is irrelevant for this private planning probe: the mine flight
        // spec collides with all teams, and `scene` already excludes its owner.
        let origin = MunitionOrigin {
            owner: actor.guid(),
            team: 0,
            weapon: u64::from(weapon.weapon_type_id),
            block: block.id,
        };
        mine_direction(
            geometry,
            scene,
            block.block_type,
            origin,
            position,
            aim,
            distance,
        )?
    } else {
        let direction = unit(std::array::from_fn(|axis| aim[axis] - position[axis]))
            .ok_or(BotSkillError::InvalidAim)?;
        match geometry.line_of_sight(position, aim) {
            Some(true) => direction,
            Some(false) => return Err(BotSkillError::SceneBlocked),
            None => return Err(BotSkillError::SceneUnknown),
        }
    };
    let guid = crate::world::next_entity_guid();
    let skin = crate::arena_skills::block_skin_type(actor.blueprint(), block.id);
    let block_hash = grid;
    let pose = ClientSnapshot {
        frame_cnt: snapshot.frame_cnt,
        pos: position,
        rotation: volley::player_emitter_rotation(direction),
        velocity: direction.map(|axis| axis * speed),
        angular_velocity: [0.0; 3],
        grounded: 0,
        in_contact: 0,
    };
    let mine_shot = (family == BotSkillFamily::Mine).then(|| volley::LauncherShot::new(
        block.block_type, weapon.weapon_type_id, block_hash, position, 0, position,
        direction, skin, None,
    ));
    let extra = mine_shot.as_ref().map(volley::LauncherShot::body_extra)
        .unwrap_or_else(|| volley::player_emitter_extra(None));
    let create = arena_messages::create_emitter(&EmitterCreate {
        guid,
        owner_id: actor.guid(),
        weapon_id: block.id,
        weapon_type: weapon.weapon_type_id,
        skin_type: skin,
        action_type_id: action_id.as_bytes(),
        combat_type: -1,
        pos: pose.pos,
        rot: pose.rotation,
        extra_args: &extra,
    })
    .map_err(BotSkillError::Encode)?;
    Ok(Some(BotSkillLaunch {
        mine_shot,
        family,
        block_type: block.block_type,
        block_hash,
        emitter: SkillEmitter {
            guid,
            owner: actor.guid(),
            block: block.id,
            weapon_type: weapon.weapon_type_id,
            skin,
            direction,
            pose,
        },
        frames: [create, arena_messages::physics_full(guid, &pose)],
    }))
}


