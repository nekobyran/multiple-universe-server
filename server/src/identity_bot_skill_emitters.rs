//! Route one accepted robot skill to the same room bodies used by players.

use std::time::Instant;

use crate::arena::combat::{CombatCatalog, EquippedWeapon, emp_trap, mines, quantum, shock};
use crate::arena::{ArenaRoom, volley};
use crate::arena_bot_skill_emitters::{self, BotSkillFamily};
use crate::arena_bots::BotFireIntent;
use crate::arena_geometry::ArenaGeometry;
use crate::munitions::SceneSweep;
use crate::munitions_scene::MunitionScene;

pub(super) fn launch(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    weapon: &EquippedWeapon,
    intent: BotFireIntent,
    geometry: &ArenaGeometry,
    placements: Option<&crate::arena_skills::PlacedSkills>,
    now: Instant,
) -> Option<Vec<Vec<u8>>> {
    let mine_scene = if mines::manages(weapon.weapon_type_id) {
        let Some(mesh) = room.munitions.ensure_mesh(geometry) else {
            eprintln!("robot minelayer for {} has no scene mesh", intent.tank_guid);
            return None;
        };
        let mut scene = MunitionScene::from_shared(mesh);
        scene.set_tanks(volley::munition_tanks(room));
        scene.ignore_player(Some(intent.tank_guid));
        Some(scene)
    } else {
        None
    };
    let actor = room.bots.actor(intent.tank_guid)?;
    let prepared = match arena_bot_skill_emitters::prepare(
        catalog,
        actor,
        intent,
        weapon,
        geometry,
        mine_scene.as_ref().map(|scene| scene as &dyn SceneSweep),
    ) {
        Ok(prepared) => prepared?,
        Err(error) => {
            eprintln!(
                "robot skill {} for {} could not launch: {error:?}",
                weapon.weapon_type_id, intent.tank_guid
            );
            return None;
        }
    };
    let detector_created = (prepared.family == BotSkillFamily::Detector)
        .then(|| prepared.frames[0].clone());
    let guide_created = (prepared.family == BotSkillFamily::Guide)
        .then(|| prepared.frames[0].clone());
    let mut frames = if prepared.family == BotSkillFamily::VentureEmp {
        Vec::with_capacity(6)
    } else {
        Vec::from(prepared.frames)
    };
    let emitter = prepared.emitter;
    match prepared.family {
        BotSkillFamily::Quantum => {
            let Some(projectile) = quantum::RoomProjectile::from_emitter(emitter, now) else {
                eprintln!(
                    "robot quantum projectile {} could not start",
                    intent.tank_guid
                );
                return None;
            };
            room.quantum.flights.push(projectile);
        }
        BotSkillFamily::Shock => {
            let Some(projectile) = shock::ShockProjectile::from_emitter(catalog, emitter, now)
            else {
                eprintln!(
                    "robot shock projectile {} could not start",
                    intent.tank_guid
                );
                return None;
            };
            room.shock_projectiles.push(projectile);
        }
        BotSkillFamily::Flash => {
            let team = crate::arena_skills::team_of(room, emitter.owner);
            let Some(projectile) =
                crate::identity::identity_flash::FlashProjectile::from_emitter(emitter, team, now)
            else {
                eprintln!(
                    "robot flash projectile {} could not start",
                    intent.tank_guid
                );
                return None;
            };
            room.flash_projectiles.push(projectile);
        }
        BotSkillFamily::Detector => {
            let team = crate::arena_skills::team_of(room, emitter.owner);
            let Some(created) = detector_created else {
                eprintln!(
                    "robot detector for {} lost its launch frame",
                    intent.tank_guid
                );
                return None;
            };
            let projectile = match crate::identity_detector_flight::projectile_from_emitter(
                emitter, created, team, now,
            ) {
                Ok(projectile) => projectile,
                Err(error) => {
                    eprintln!(
                        "robot detector for {} could not launch: {error}",
                        intent.tank_guid
                    );
                    return None;
                }
            };
            room.detector_flights.push(projectile);
        }
        BotSkillFamily::Balloon => {
            let launch = match room.balloon_bombs.launch_robot(
                catalog,
                &emitter,
                prepared.block_hash,
                now,
            ) {
                Ok(launch) => launch,
                Err(error) => {
                    eprintln!(
                        "robot balloon for {} could not launch: {error:?}",
                        intent.tank_guid
                    );
                    return None;
                }
            };
            match launch.presentation() {
                Ok(frame) => frames.push(frame),
                Err(error) => {
                    room.balloon_bombs.discard_flight(launch.projectile_guid);
                    eprintln!(
                        "robot balloon emitter encoding failed for {}: {error}",
                        intent.tank_guid
                    );
                    return None;
                }
            }
        }
        BotSkillFamily::Guide => {
            let Some(create_frame) = guide_created else {
                eprintln!(
                    "robot guide missile for {} lost its launch frame",
                    intent.tank_guid
                );
                return None;
            };
            let projectile = match crate::identity::identity_guide_3604010::launch_bot(
                room,
                emitter,
                intent.target_guid,
                create_frame,
                geometry,
                placements,
                now,
            ) {
                Ok(projectile) => projectile,
                Err(error) => {
                    eprintln!(
                        "robot guide missile for {} could not launch: {error:?}",
                        intent.tank_guid
                    );
                    return None;
                }
            };
            room.guide_projectiles.push(projectile);
        }
        BotSkillFamily::AirDefence => {
            let mut airdefence = std::mem::take(&mut room.airdefence);
            let result = airdefence.launch_bot(room, emitter, geometry, placements, now);
            room.airdefence = airdefence;
            if let Err(error) = result {
                eprintln!(
                    "robot air defence for {} could not launch: {error:?}",
                    intent.tank_guid
                );
                return None;
            }
        }
        BotSkillFamily::Mine => {
            let team = crate::arena_skills::team_of(room, emitter.owner);
            let shot = prepared.mine_shot.expect("minelayer launch has a shot");
            if let Some(muzzle) = shot.muzzle_action(catalog, &weapon.config, emitter.owner, emitter.block) {
                frames.insert(0, muzzle);
            }
            let projectile = match mines::MineProjectile::from_emitter(
                prepared.block_type,
                team,
                emitter,
                shot,
                now,
            ) {
                Ok(projectile) => projectile,
                Err(error) => {
                    eprintln!(
                        "robot minelayer for {} could not launch: {error}",
                        intent.tank_guid
                    );
                    return None;
                }
            };
            room.minelayers.flight.push(projectile);
        }
        BotSkillFamily::Emp => {
            let team = crate::arena_skills::team_of(room, emitter.owner);
            let projectile = match emp_trap::EmpProjectile::from_emitter(
                catalog,
                intent.block_guid,
                prepared.block_type,
                weapon,
                emitter,
                team,
                now,
            ) {
                Ok(projectile) => projectile,
                Err(error) => {
                    eprintln!(
                        "robot emp for {} could not launch: {error:?}",
                        intent.tank_guid
                    );
                    return None;
                }
            };
            room.emp_projectiles.push(projectile);
        }
        BotSkillFamily::VentureEmp => {
            let team = crate::arena_skills::team_of(room, emitter.owner);
            let shots = match emp_trap::venture::from_emitter(
                catalog,
                prepared.block_type,
                weapon,
                emitter,
                None,
                team,
                now,
            ) {
                Ok(shots) => shots,
                Err(error) => {
                    eprintln!(
                        "robot venture emp for {} could not launch: {error:?}",
                        intent.tank_guid
                    );
                    return None;
                }
            };
            for (projectile, emitted) in shots {
                room.emp_projectiles.push(projectile);
                frames.extend(emitted);
            }
        }
    }
    Some(frames)
}
