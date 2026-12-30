//! Room assembly for reconstructed 3104020 target-guided emitters.
//!
//! A volley divides its emitters among targets. Flight uses the recovered
//! `emit_3104020` fields and the generic `bullet_steering` force/impulse
//! formula; the client binding to hive is inferred, not directly recorded.
//! The contact-window interpretation remains a private rule.
//! Each contact against a live, non-showroom enemy settles the publicly
//! measured 40 HP per projectile on the directly reached hull block and, for
//! the native contact `overlap_3104020` action, on every other enemy hull block
//! inside the recovered `emit_3104020.geom.size` envelope. The row carries no
//! distance-attenuation field, so the same 40-point amount is used for each
//! block once. Shield, building, split and vehicle force remain outside the
//! recovered data.

use std::collections::VecDeque;
use std::time::Instant;

use super::{
    IdentityCore, IdentityError, identity_gravity_gun, identity_guide_3604010, identity_magnet,
    unix_millis,
};
use crate::arena::combat::{
    CombatCatalog, CombatRequest, bomb_plane_flight::{alive, hostile},
};
use crate::arena_cluster_tracker::ClusterHulls;
use crate::arena::{ArenaRoom, MemberId, Participation, RoomId};
use crate::arena_cluster_tracker::{
    self as cluster, ClusterEnd, ClusterError, ClusterFlight, ClusterKind, ClusterScene,
    ClusterShield,
};
use crate::arena_geometry::ArenaGeometry;
use crate::arena_guide_3604010::GuideContactKind;
use crate::arena_infinite::{ArenaFrame, ArenaPhase, DamageSource};
use crate::arena_messages::{self, EmitterDestroyReason};
use crate::arena_skills::PlacedSkills;

#[path = "identity_cluster_showroom_energy.rs"]
mod showroom_energy;
pub(crate) use showroom_energy::{RoomShowroomEnergy, energy_frame as showroom_energy_frame, training_ultimate};

pub(crate) fn manages(block_type: u32, weapon_type: u32) -> bool {
    matches!(
        cluster::classify(block_type, weapon_type),
        ClusterKind::Normal | ClusterKind::Showroom | ClusterKind::ModeVariant
    )
}

/// 3104022 is a skill-only mode replacement, not an independent block. Its
/// original link to 3104020's emitter has not been established.
pub(crate) fn is_mode_variant(block_type: u32, weapon_type: u32) -> bool {
    cluster::classify(block_type, weapon_type) == ClusterKind::ModeVariant
}

#[derive(Debug)]
pub(crate) enum ClusterLaunchError {
    WrongRequest,
    Domain(ClusterError),
}

pub(crate) struct ClusterPrepared {
    flight: ClusterFlight,
    frames: [Vec<u8>; 2],
    aggregate: Option<bool>,
}

enum LaunchState {
    Waiting {
        origin: crate::client_gameplay::ClientSnapshot,
        aggregate: Option<bool>,
    },
    Flying(Vec<u8>),
}

pub(crate) struct ClusterProjectile {
    flight: ClusterFlight,
    pub(super) last_tick: Instant,
    launch: LaunchState,
}

impl ClusterProjectile {
    pub(crate) fn waiting_for(&self, owner: u64) -> bool {
        self.flight.emitter.owner == owner && matches!(self.launch, LaunchState::Waiting { .. })
    }
}

/// Footage shows simultaneous left/right muzzle flashes in successive waves.
/// One scene step per pair approximates the recorded burst. Keep absolute
/// deadlines so a delayed room tick advances each round by its own age.
pub(super) fn start_salvo(
    room: &mut ArenaRoom,
    ticket: MemberId,
    now: Instant,
    launches: Vec<ClusterPrepared>,
    output: &mut crate::arena::combat::CombatOutput,
) {
    let origin = room.members[&ticket].snapshot;
    for (shot, prepared) in launches.into_iter().enumerate() {
        let wave = shot / 2;
        let delay = std::time::Duration::from_secs_f64(
            wave as f64 / f64::from(crate::arena::SCENE_PHYSICS_HZ),
        );
        let launch = if wave == 0 {
            let create = prepared.frames[0].clone();
            output.owner.extend(prepared.frames.iter().cloned());
            output.observers.extend(prepared.frames);
            LaunchState::Flying(create)
        } else {
            LaunchState::Waiting { origin, aggregate: prepared.aggregate }
        };
        room.cluster_projectiles.push(ClusterProjectile {
            flight: prepared.flight,
            last_tick: now + delay,
            launch,
        });
    }
}

/// Preparing produces no room insertion or outbound frames. Session admission
/// and the existing ammunition/cooldown gate remain owned by the caller.
pub(crate) fn prepare<F>(
    room: &ArenaRoom,
    catalog: &CombatCatalog,
    ticket: MemberId,
    request: &CombatRequest,
    fallback_geometry: &ArenaGeometry,
    placements: Option<&PlacedSkills>,
    now: Instant,
    online: F,
) -> Result<Vec<ClusterPrepared>, ClusterLaunchError>
where
    F: Fn(MemberId) -> bool,
{
    let CombatRequest::Skill { tank_guid, extra_kwargs, .. } = request else {
        return Err(ClusterLaunchError::WrongRequest);
    };
    let geometry = room.geometry.as_deref().unwrap_or(fallback_geometry);
    let hulls = ClusterHulls::new(room);
    let scene = ClusterScene::new(room, geometry, &hulls, *tank_guid, placements);
    cluster::prepare(room, catalog, ticket, request, &scene, now, online)
        .map_err(ClusterLaunchError::Domain)
        .map(|launches| {
            launches
                .into_iter()
                .map(|launch| ClusterPrepared {
                    flight: launch.flight,
                    frames: launch.frames,
                    aggregate: extra_kwargs.get("button_aggregate").and_then(serde_json::Value::as_bool),
                })
                .collect()
        })
}

/// Replay only to a newly entering client, after its source vehicles exist.
/// Do not broadcast this or call it again for the same scene-entry sequence.
pub(crate) fn entry_frames(room: &ArenaRoom) -> Vec<Vec<u8>> {
    room.cluster_projectiles
        .iter()
        .filter_map(|projectile| {
            let LaunchState::Flying(create) = &projectile.launch else {
                return None;
            };
            Some([
                create.clone(),
                arena_messages::physics_full(
                    projectile.flight.emitter.guid,
                    &projectile.flight.emitter.pose,
                ),
            ])
        })
        .flatten()
        .collect()
}

impl IdentityCore {
    pub(super) fn tick_room_cluster_showroom_energy(
        &mut self,
        now: Instant,
    ) -> Result<(), IdentityError> {
        for room_id in self.rooms.ids() {
            let allowed = self.held_weapons_allowed(room_id);
            let sessions = &self.game_sessions;
            let Some(room) = self.rooms.get_mut(room_id) else {
                continue;
            };
            if !matches!(room.match_type(), 400 | 402 | 1200..=1202) {
                continue;
            }
            let mut energy = std::mem::take(&mut room.cluster_showroom_energy);
            let frames = energy.tick(room, &self.config.combat, now, |ticket| {
                allowed
                    && identity_gravity_gun::session_can_control(
                        sessions.get(&ticket).and_then(Option::as_ref),
                        room_id,
                    )
            });
            room.cluster_showroom_energy = energy;
            self.deliver_cluster_frames(room_id, frames)?;
        }
        Ok(())
    }

    pub(super) fn tick_room_cluster_tracker(&mut self, now: Instant) -> Result<(), IdentityError> {
        self.tick_cluster_showroom_target_cleanup()?;
        self.tick_room_cluster_showroom_energy(now)?;
        for room_id in self.rooms.ids() {
            let allowed = self.held_weapons_allowed(room_id);
            let Some(room) = self.rooms.get_mut(room_id) else {
                continue;
            };
            if room.cluster_projectiles.is_empty() {
                continue;
            }
            if allowed {
                identity_magnet::refresh_fixed_combat_teams(room, self.mode_matches.get(&room_id));
            }
            let mut pending: VecDeque<_> = std::mem::take(&mut room.cluster_projectiles).into();
            let mut hulls = None;
            while let Some(projectile) = pending.pop_front() {
                if let Err(error) = self.tick_cluster_projectile(room_id, projectile, now, &mut hulls) {
                    if let Some(room) = self.rooms.get_mut(room_id) {
                        room.cluster_projectiles.extend(pending);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn tick_cluster_projectile(
        &mut self,
        room_id: RoomId,
        mut projectile: ClusterProjectile,
        now: Instant,
        hulls: &mut Option<ClusterHulls>,
    ) -> Result<(), IdentityError> {
        let allowed = self.held_weapons_allowed(room_id);
        let sessions = &self.game_sessions;
        let Some(room) = self.rooms.get_mut(room_id) else {
            return Ok(());
        };
        let guid = projectile.flight.emitter.guid;
        let weapon_type = projectile.flight.emitter.weapon_type;
        let owner = projectile.flight.emitter.owner;
        let online = |ticket: MemberId| {
            identity_gravity_gun::session_can_control(
                sessions.get(&ticket).and_then(Option::as_ref),
                room_id,
            )
        };
        let owner_present = room
            .members
            .iter()
            .find(|(_, member)| member.player.id.get() as u64 == owner)
            .is_some_and(|(&ticket, member)| {
                online(ticket)
                    && member.entered
                    && !member.dismantled
                    && member.participation == Participation::Combat
                    && alive(room, owner)
            });
        let running = allowed
            && owner_present
            && room.accepting_entrants
            && !room
                .infinite
                .as_ref()
                .is_some_and(|rules| rules.phase() == ArenaPhase::Ended);
        let mut frames = Vec::new();
        let mut encoding_error = None;
        let mut keep = false;
        let mut settled_hits = Vec::new();
        let mut terminal_after_hit = None;

        if let LaunchState::Waiting { origin, aggregate } = projectile.launch {
            let block = projectile.flight.emitter.block;
            let Some(member) = room.members.values().find(|m| m.player.id.get() as u64 == owner)
            else {
                return Ok(());
            };
            if !running || !member.skills.contains_key(&block)
                || !member.health.values().any(|h| h.block_guid == block && h.hp > 0)
            {
                // No client has seen this round. Do not send a phantom Game510.
                return Ok(());
            }
            if now < projectile.last_tick {
                room.cluster_projectiles.push(projectile);
                return Ok(());
            }
            projectile.flight.move_muzzle(origin, member.snapshot);
            let extra = crate::arena::volley::player_emitter_extra(aggregate);
            let launch = projectile.flight.emitter.launch_frames("emit_3104020", &extra)
                .map_err(|_| IdentityError::Protocol)?;
            projectile.launch = LaunchState::Flying(launch[0].clone());
            frames.extend(launch.into_iter().map(|body| ArenaFrame { to: None, body }));
        }

        if running {
            let Some(elapsed) = now.checked_duration_since(projectile.last_tick) else {
                eprintln!("cluster flight {guid} has non-monotonic room time");
                room.cluster_projectiles.push(projectile);
                return Ok(());
            };
            let geometry = room
                .geometry
                .clone()
                .unwrap_or_else(|| self.arena_geometry.clone());
            let scene = ClusterScene::new(
                room,
                &geometry,
                hulls.get_or_insert_with(|| ClusterHulls::new(room)),
                owner,
                self.skill_placements.get(&room_id),
            );
            match projectile
                .flight
                .advance(elapsed, room, &scene, now, online)
            {
                Ok(tick) => {
                    projectile.last_tick = now;
                    projectile.flight.emitter.pose.frame_cnt =
                        projectile.flight.emitter.pose.frame_cnt.wrapping_add(1);
                    frames.push(ArenaFrame {
                        to: None,
                        body: arena_messages::physics_full(guid, &projectile.flight.emitter.pose),
                    });
                    match tick.end {
                        None => keep = true,
                        Some(ClusterEnd::Contact {
                            position, target, ..
                        }) => {
                            let shield = target.map_or(ClusterShield::None, |target| {
                                match identity_guide_3604010::shield_kind(room, target) {
                                    GuideContactKind::WorldOrHull => ClusterShield::None,
                                    GuideContactKind::OrdinaryShield => ClusterShield::Ordinary,
                                    GuideContactKind::UltimateShield => ClusterShield::Ultimate,
                                }
                            });
                            let actions = projectile
                                .flight
                                .impact_actions(room, target, shield, now, online);
                            let session = (guid % u64::from(u32::MAX)) as u32 + 1;
                            let hits = if weapon_type == cluster::SHOWROOM_TYPE {
                                Vec::new()
                            } else {
                                settle_cluster_contact_damage(
                                    room,
                                    &self.config.combat,
                                    owner,
                                    &online,
                                    projectile.flight.blast_radius(),
                                    position,
                                    target,
                                    shield,
                                    now,
                                )
                            };
                            match projectile.flight.impact_frames(&actions, position, session) {
                                Ok(bodies) => frames.extend(
                                    bodies.into_iter().map(|body| ArenaFrame { to: None, body }),
                                ),
                                Err(error) => {
                                    eprintln!(
                                        "cluster flight {guid} action encoding failed: {error}"
                                    );
                                    encoding_error = Some(IdentityError::Protocol);
                                }
                            }
                            let terminal = ArenaFrame {
                                to: None,
                                body: arena_messages::delete_emitter(
                                    guid,
                                    weapon_type,
                                    EmitterDestroyReason::Hit,
                                ),
                            };
                            if hits.iter().any(|(hit, _)| hit.broken || hit.core_broken) {
                                *hulls = None;
                            }
                            if !hits.is_empty() {
                                terminal_after_hit = Some(terminal);
                                settled_hits = hits;
                            } else {
                                frames.push(terminal);
                            }
                        }
                        Some(
                            ClusterEnd::Expired { .. }
                            | ClusterEnd::OutOfRange { .. }
                            | ClusterEnd::Cancelled { .. },
                        ) => {
                            frames.push(ArenaFrame {
                                to: None,
                                body: arena_messages::delete_emitter(
                                    guid,
                                    weapon_type,
                                    EmitterDestroyReason::Removed,
                                ),
                            });
                        }
                    }
                }
                Err(error) => {
                    eprintln!("cluster flight {guid} stopped: {error:?}");
                    frames.push(ArenaFrame {
                        to: None,
                        body: arena_messages::delete_emitter(
                            guid,
                            weapon_type,
                            EmitterDestroyReason::Removed,
                        ),
                    });
                }
            }
        } else {
            projectile.flight.cancel();
            frames.push(ArenaFrame {
                to: None,
                body: arena_messages::delete_emitter(
                    guid,
                    weapon_type,
                    EmitterDestroyReason::Removed,
                ),
            });
        }
        if keep {
            room.cluster_projectiles.push(projectile);
        }
        let mut error = encoding_error;
        if let Err(issue) = self.deliver_cluster_frames(room_id, frames)
            && error.is_none()
        {
            error = Some(issue);
        }
        if !settled_hits.is_empty()
            && let Ok(millis) = unix_millis()
        {
            let hit_at = millis as f64 / 1000.0;
            for (outcome, attacker) in settled_hits {
                let result = self
                    .room_hit_tick(
                        room_id,
                        outcome,
                        DamageSource::shot_by(attacker, weapon_type),
                        hit_at,
                    )
                    .and_then(|tick| self.apply_arena_tick(room_id, None, tick).map(|_| ()));
                if error.is_none() {
                    if let Err(issue) = result {
                        error = Some(issue);
                    }
                } else if let Err(issue) = result {
                    eprintln!("cluster contact settlement failed: {issue}");
                }
            }
        }
        if let Some(frame) = terminal_after_hit
            && let Err(issue) = self.deliver_cluster_frames(room_id, vec![frame])
            && error.is_none()
        {
            error = Some(issue);
        }
        error.map_or(Ok(()), Err)
    }

    fn deliver_cluster_frames(
        &mut self,
        room_id: RoomId,
        frames: Vec<ArenaFrame>,
    ) -> Result<(), IdentityError> {
        let Some(room) = self.rooms.get(room_id) else {
            return Ok(());
        };
        let (_, deliveries) = Self::split_arena_frames(room, frames, None);
        let mut first_error = None;
        for (ticket, messages) in deliveries {
            if let Err(error) = self.deliver(ticket, messages) {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    eprintln!("cluster emitter delivery failed: {error}");
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Settle one hive contact. The native `emit_3104020.action` lists both
/// `overlap_3104020` and `damage_3104020` at contact, so the directly reached
/// hull block and every other hostile hull block whose center lies inside the
/// recovered emitter envelope each take the measured 40 once. `damage_3104020`
/// also appears on ordinary barrier contacts without a shield pool value.
/// A disabled generator is instead a physical hull block. The ultimate
/// barrier branch contains neither damage nor overlap.
pub(super) fn settle_cluster_contact_damage<F>(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    attacker: u64,
    online: &F,
    radius: f32,
    position: [f32; 3],
    direct: Option<crate::munitions::SweepTarget>,
    shield: ClusterShield,
    now: Instant,
) -> Vec<(crate::arena::HitOutcome, u64)>
where
    F: Fn(MemberId) -> bool,
{
    if shield == ClusterShield::Ultimate {
        return Vec::new();
    }
    let target_online = |room: &ArenaRoom, guid: u64| {
        room.bots.actor(guid).is_some()
            || room
                .members
                .iter()
                .find(|(_, member)| member.player.id.get() as u64 == guid)
                .is_some_and(|(&ticket, member)| {
                    online(ticket)
                        && member.entered
                        && !member.dismantled
                        && member.participation == Participation::Combat
                })
    };
    let mut outcomes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(hit) = direct
        && shield == ClusterShield::None
        && let Ok(hash) = u32::try_from(hit.block)
        && seen.insert((hit.player, hash))
        && let Some(settled) = settle_cluster_block_damage(
            room,
            catalog,
            attacker,
            position,
            hit.player,
            hash,
            target_online(room, hit.player),
            true,
            now,
        )
    {
        outcomes.push(settled);
    }
    let exclude = direct.and_then(|hit| {
        u32::try_from(hit.block)
            .ok()
            .map(|hash| (hit.player, hash))
    });
    for hit in crate::arena::volley::grenade_targets(room, attacker, position, radius, exclude) {
        if seen.insert((hit.target, hit.block_hash))
            && let Some(settled) = settle_cluster_block_damage(
                room,
                catalog,
                attacker,
                position,
                hit.target,
                hit.block_hash,
                target_online(room, hit.target),
                false,
                now,
            )
        {
            outcomes.push(settled);
        }
    }
    outcomes
}

fn settle_cluster_block_damage(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    attacker: u64,
    origin: [f32; 3],
    target: u64,
    hash: u32,
    target_online: bool,
    direct_hull: bool,
    now: Instant,
) -> Option<(crate::arena::HitOutcome, u64)> {
    let member = room
        .members
        .iter()
        .find(|(_, member)| member.player.id.get() as u64 == target)
        .map(|(&ticket, _)| ticket);
    if !target_online
        || !hostile(room, attacker, target, member.is_none(), now)
        || room.bots.is_protected(target)
        || member.is_some_and(|ticket| {
            room.members[&ticket]
                .protected_until
                .is_some_and(|until| now < until)
        })
    {
        return None;
    }
    let block_type = match member {
        Some(ticket) => room.members[&ticket].health.get(&hash)?.block_type,
        None => room.bots.health(target)?.get(&hash)?.block_type,
    };
    if crate::arena::combat::is_shield_block(block_type)
        || crate::arena::combat::is_ult_shield_block(block_type)
    {
        if !direct_hull {
            return None;
        }
        let hit = crate::arena::combat::hitscan::HitTarget { target, block_hash: hash };
        let outcome = room.hit_generator_hull(
            member, hit, cluster::MEASURED_CORE_DAMAGE, b"damage_3104020",
            attacker, origin, catalog,
        )?;
        room.reveal_after_damage(target);
        return Some((outcome, attacker));
    }
    let break_core = !room
        .infinite
        .as_ref()
        .is_some_and(|rules| rules.phase() == ArenaPhase::Running);
    let damage = cluster::MEASURED_CORE_DAMAGE;
    let outcome = match member {
        Some(ticket) => room.resolve_member_hit(
            ticket,
            hash,
            damage,
            b"damage_3104020",
            attacker,
            origin,
            break_core,
            catalog,
        ),
        None => room.resolve_bot_hit_from(
            attacker,
            target,
            hash,
            damage,
            b"damage_3104020",
            break_core,
            catalog,
        ),
    }?;
    room.reveal_after_damage(target);
    Some((outcome, attacker))
}
