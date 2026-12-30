//! Client hit reports share one timing window per equipped weapon, across
//! hull hits, shield hits and the alternate combat-action report.

use super::*;

pub(super) type WeaponKey = (crate::arena::RoomId, u64, u64);

/// A few older single-gun reports do not carry a matching address. They
/// cannot pick another weapon's cooldown when there is only one candidate.
/// With multiple mounts, require the native GUID or grid hash to match.
fn reported_weapon(
    plan: &crate::trial_messages::BlueprintData,
    block_type: u32,
    matches: impl Fn(&crate::trial_messages::BlueprintBlock) -> bool,
) -> Option<&crate::trial_messages::BlueprintBlock> {
    let mut guns = plan.plan.iter().filter(|block| block.block_type == block_type);
    let first = guns.next()?;
    if matches(first) {
        return Some(first);
    }
    let Some(second) = guns.next() else { return Some(first) };
    std::iter::once(second).chain(guns).find(|block| matches(block))
}

impl IdentityCore {
    /// Game3020 `s_bullet_hit_target`: the firing client reports the block its
    /// projectile hit (`weapon_block_type`, `tank_guid`, `block_hash`,
    /// `bullet_guid`). The original server owns absolute HP, so this settles the
    /// projectile path with the same bodies as the native raycast path: Game301
    /// for every observer (the shooter included), Game1021 plus Game1022 carry
    /// the tank's new mass when the block breaks, and Game1030 goes to the
    /// victim alone.
    pub(super) fn game_bullet_hit(
        &mut self,
        game: &GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        use crate::arena::combat::EquipmentControl;
        let hit = crate::arena::combat::decode_bullet_hit(payload)
            .map_err(|_| IdentityError::Protocol)?;
        let room_id = game.arena.ok_or(IdentityError::WrongPhase)?;
        if self
            .mode_matches
            .get(&room_id)
            .is_some_and(|mode| !mode.weapons_allowed())
        {
            return Ok(Vec::new());
        }
        let attacker = game.player.get() as u64;
        if hit.tank_guid == 0 || hit.tank_guid == attacker || hit.bullet_guid == 0
            || crate::arena::combat::missile_action::is_player_guided(hit.weapon_block_type)
            || hit.weapon_block_type == crate::arena::combat::charge_ray_runtime::WEAPON_TYPE
            || hit.weapon_block_type == identity_piercing_ray_3104010::WEAPON_TYPE
            || identity_stage_gatling::owns(game, hit.weapon_block_type)
        {
            return Ok(Vec::new());
        }
        if crate::arena::combat::room_settles_player_projectile_damage(hit.weapon_block_type) {
            return Ok(Vec::new());
        }
        // The 10 s capture preparation is a no-damage window; dropping the
        // report before settlement also keeps every block at full HP.
        if self
            .mode_matches
            .get(&room_id)
            .is_some_and(modes::ModeMatch::is_preparing_capture)
        {
            return Ok(Vec::new());
        }
        let mode_active = self.mode_matches.contains_key(&room_id);
        let mode_ended = self
            .mode_matches
            .get(&room_id)
            .is_some_and(modes::ModeMatch::is_ended);
        let mut placed_frames = Vec::new();
        let mut placed_target: Option<(u64, u16)> = None;
        let mut hand_gun_rejection: Option<(&'static str, String)> = None;
        let mut hand_gun_note: Option<(&'static str, String)> = None;
        let mut hand_gun_window: Option<(WeaponKey, f32)> = None;
        let mut generic_rejection: Option<(&'static str, String)> = None;
        let mut generic_window: Option<(WeaponKey, f32)> = None;
        let prepared = 'prepare: {
            let room = self
                .rooms
                .get(room_id)
                .ok_or(IdentityError::WrongPhase)?;
            if room
                .infinite
                .as_ref()
                .is_some_and(|rules| rules.phase() == crate::arena_infinite::ArenaPhase::Ended)
                || mode_ended
            {
                return Ok(Vec::new());
            }
            let member = room
                .members
                .get(&game.ticket)
                .ok_or(IdentityError::WrongPhase)?;
            if !member.entered || member.participation != crate::arena::Participation::Combat {
                return Ok(Vec::new());
            }
            if room.has_spec_perm(attacker, crate::combat_status::COMBAT_SPEC_INVISIBLE) {
                return Ok(Vec::new());
            }
            let garage = crate::blueprints::garage_mode(member.plan.id);
            let equipped = reported_weapon(&member.plan, hit.weapon_block_type, |block| {
                <[i16; 3]>::try_from(block.position.as_slice()).is_ok_and(|grid| {
                    crate::arena::combat::grid_position_key(grid) == hit.weapon_hash
                })
            });
            let equipped_weapon = equipped.and_then(|block| {
                self.config
                    .combat
                    .weapon(garage, block, EquipmentControl::Player)
            });
            if equipped_weapon.as_ref().is_some_and(|weapon| {
                crate::arena::combat::skill_emitter::manages(weapon.weapon_type_id)
                    || crate::arena::combat::emp_trap::venture::manages(hit.weapon_block_type, weapon.weapon_type_id)
                    || identity_airdefence::manages(hit.weapon_block_type, weapon.weapon_type_id)
                    || crate::arena::combat::balloon_bomb::manages(
                        hit.weapon_block_type,
                        weapon.weapon_type_id,
                    )
            }) {
                // These skill endpoints are room-owned. None of the recovered
                // emitter branches delegates an HP hit to the client.
                return Ok(Vec::new());
            }
            // The physical block first selects its native skill; the action
            // and profile then follow that skill id. A shared AI weapon id
            // must not inherit damage from a different physical tier.
            let action_type = equipped_weapon
                .as_ref()
                .and_then(|weapon| self.config.combat.damage_action_id(weapon.weapon_type_id))
                .or_else(|| self.config.combat.damage_action_id(hit.weapon_block_type))
                .unwrap_or("damage_4020")
                .as_bytes()
                .to_vec();
            let mut damage = equipped_weapon
                .as_ref()
                .and_then(|weapon| weapon.config.damage);
            let target_ticket = room
                .members
                .iter()
                .find(|(_, member)| member.player.id.get() as u64 == hit.tank_guid)
                .map(|(ticket, _)| *ticket);
            let checked_at = Instant::now();
            let mode = self.mode_matches.get(&room_id);
            let remote_target = self.remote_bombs.target_block(
                room_id, room, mode, hit.tank_guid, hit.block_hash, checked_at,
            );
            let controlled = self.remote_bombs.collision_proxies(room_id, room, mode, checked_at);
            let scene = room.geometry.as_deref().or_else(|| {
                remote_target.as_ref().map(|_| self.arena_geometry.as_ref())
            });
            let target_center = if let Some(ticket) = target_ticket {
                let Some(target) = room.members.get(&ticket) else {
                    return Ok(Vec::new());
                };
                if !target.entered
                    || target.participation != crate::arena::Participation::Combat
                    || !target.health.contains_key(&hit.block_hash)
                {
                    return Ok(Vec::new());
                }
                room.target_block_center(hit.tank_guid, hit.block_hash)
            } else if let Some(target) = room.bots.actor(hit.tank_guid) {
                if room
                    .bots
                    .health(hit.tank_guid)
                    .is_none_or(|health| !health.contains_key(&hit.block_hash))
                {
                    return Ok(Vec::new());
                }
                Some(crate::arena::volley::block_world_position(
                    target.snapshot(),
                    hit.block_hash,
                ))
            } else {
                remote_target.map(|target| target.center)
            };
            let mut attacker_pos = member.snapshot.pos;
            // 碧蓝使者 hand guns report Game3020, so the server has to verify
            // the equipped block, the recovered 250-cell range in scene units,
            // the scene path and the fire cadence before settling the
            // 200/220 player-measured hit.
            // The reported block type is classified through the catalog even
            // when the attacker does not carry it, so a forged hand-gun report
            // cannot fall back to the generic 40-damage projectile path.
            if is_hand_gun_report(&self.config.combat, garage, hit.weapon_block_type) {
                let Some(block) = equipped else {
                    hand_gun_rejection = Some((
                        "attacker has no equipped block of the reported type",
                        format!("reported block type {}", hit.weapon_block_type),
                    ));
                    break 'prepare None;
                };
                let Some(weapon) =
                    self.config.combat.weapon(garage, block, EquipmentControl::Player)
                else {
                    hand_gun_rejection = Some((
                        "reported block has no recovered hand-gun row",
                        format!("reported block type {}", hit.weapon_block_type),
                    ));
                    break 'prepare None;
                };
                if !is_hand_gun_skill(&weapon.config) {
                    hand_gun_rejection = Some((
                        "reported block is not a hand gun",
                        format!(
                            "block {} resolves to component {:?}",
                            hit.weapon_block_type, weapon.config.weapon_component
                        ),
                    ));
                    break 'prepare None;
                }
                hand_gun_window = Some((
                    (room_id, attacker, block.id),
                    hand_gun_interval(&weapon.config),
                ));
                if let Some(target_center) = target_center {
                    let range = skill_scene_range(weapon.config.max_distance)
                        .unwrap_or(HAND_GUN_MAX_DISTANCE);
                    let origin = member
                        .barrels
                        .get(&block.id)
                        .and_then(|barrel| barrel.positions.get(barrel.selected_or_only()?).copied())
                        .unwrap_or(member.snapshot.pos);
                    let delta = [
                        target_center[0] - origin[0],
                        target_center[1] - origin[1],
                        target_center[2] - origin[2],
                    ];
                    let distance = delta.iter().map(|value| value * value).sum::<f32>().sqrt();
                    if !distance.is_finite() || distance <= 1e-4 {
                        hand_gun_rejection = Some((
                            "hand-gun target position is degenerate",
                            format!("distance {distance}"),
                        ));
                        break 'prepare None;
                    }
                    if distance > range {
                        hand_gun_rejection = Some((
                            "hand-gun target is outside recovered range",
                            format!("distance {distance:.2} > max_distance {range:.2}"),
                        ));
                        break 'prepare None;
                    }
                    if let Some(geometry) = scene {
                        match geometry.raycast(origin, delta, distance) {
                            crate::arena_geometry::RaySample::Hit {
                                distance: wall_distance,
                                ..
                            } if wall_distance + 0.05 < distance => {
                                hand_gun_rejection = Some((
                                    "scene geometry blocks the hand-gun ray",
                                    format!("wall {wall_distance:.2} < target {distance:.2}"),
                                ));
                                break 'prepare None;
                            }
                            crate::arena_geometry::RaySample::OutsideDomain if remote_target.is_some() => {
                                break 'prepare None;
                            }
                            crate::arena_geometry::RaySample::OutsideDomain => {
                                hand_gun_note = Some((
                                    "scene geometry outside domain; occlusion check skipped",
                                    format!("origin {origin:?} target {target_center:?}"),
                                ));
                            }
                            crate::arena_geometry::RaySample::Hit { .. }
                            | crate::arena_geometry::RaySample::Clear => {}
                        }
                    } else {
                        hand_gun_note = Some((
                            "room has no scene geometry; occlusion check skipped",
                            format!("room {room_id}"),
                        ));
                    }
                    let first = crate::arena::combat::hitscan::first_block_along_with_controlled_vehicles(
                        room,
                        attacker,
                        origin,
                        target_center,
                        range,
                        &controlled,
                    );
                    if first.is_none_or(|first| {
                        first.target != hit.tank_guid || first.block_hash != hit.block_hash
                    }) {
                        hand_gun_rejection = Some((
                            "hand-gun report does not name the first tank block",
                            format!(
                                "reported {}:{}, first {first:?}",
                                hit.tank_guid, hit.block_hash
                            ),
                        ));
                        break 'prepare None;
                    }
                    let Some(measured) = weapon
                        .config
                        .damage
                        .or_else(|| hand_gun_damage(hit.weapon_block_type))
                    else {
                        hand_gun_rejection = Some((
                            "hand-gun block has no recovered HP profile",
                            format!("reported block type {}", hit.weapon_block_type),
                        ));
                        break 'prepare None;
                    };
                    damage = Some(measured);
                    attacker_pos = origin;
                }
            } else if let Some(target_center) = target_center {
                let Some(block) = equipped else {
                    generic_rejection = Some((
                        "attacker has no equipped block of the reported type",
                        format!("reported block type {}", hit.weapon_block_type),
                    ));
                    break 'prepare None;
                };
                let Some(weapon) =
                    self.config.combat.weapon(garage, block, EquipmentControl::Player)
                else {
                    generic_rejection = Some((
                        "reported block has no recovered weapon row",
                        format!("reported block type {}", hit.weapon_block_type),
                    ));
                    break 'prepare None;
                };
                let Some(recovered_damage) = crate::arena::combat::reported_shot_damage(
                    hit.weapon_block_type,
                    weapon.config.damage,
                ) else {
                    generic_rejection = Some((
                        "reported projectile has no resolvable damage",
                        format!("reported block type {}", hit.weapon_block_type),
                    ));
                    break 'prepare None;
                };
                damage = Some(recovered_damage);
                let origin = member
                    .barrels
                    .get(&block.id)
                    .and_then(|barrel| barrel.positions.get(barrel.selected_or_only()?).copied())
                    .unwrap_or(member.snapshot.pos);
                let delta: [f32; 3] =
                    std::array::from_fn(|axis| target_center[axis] - origin[axis]);
                let distance = delta.iter().map(|value| value * value).sum::<f32>().sqrt();
                if !distance.is_finite() || distance <= 1e-4 {
                    generic_rejection = Some((
                        "projectile target position is degenerate",
                        format!("distance {distance}"),
                    ));
                    break 'prepare None;
                }
                let range = skill_scene_range(weapon.config.max_distance);
                if let Some(range) = range
                    && distance > range
                {
                    generic_rejection = Some((
                        "projectile target is outside recovered range",
                        format!("distance {distance:.2} > max_distance {range:.2}"),
                    ));
                    break 'prepare None;
                }
                if let Some(geometry) = scene {
                    let direction = delta.map(|value| value / distance);
                    match geometry.raycast(origin, direction, distance) {
                        crate::arena_geometry::RaySample::Hit {
                            distance: wall_distance,
                            ..
                        } if wall_distance + 0.05 < distance => {
                            generic_rejection = Some((
                                "scene geometry blocks the projectile ray",
                                format!("wall {wall_distance:.2} < target {distance:.2}"),
                            ));
                            break 'prepare None;
                        }
                        crate::arena_geometry::RaySample::OutsideDomain if remote_target.is_some() => {
                            break 'prepare None;
                        }
                        crate::arena_geometry::RaySample::Hit { .. }
                        | crate::arena_geometry::RaySample::Clear
                        | crate::arena_geometry::RaySample::OutsideDomain => {}
                    }
                }
                let first = crate::arena::combat::hitscan::first_block_along_with_controlled_vehicles(
                    room,
                    attacker,
                    origin,
                    target_center,
                    range.unwrap_or(f32::INFINITY),
                    &controlled,
                );
                if first.is_none_or(|first| {
                    first.target != hit.tank_guid || first.block_hash != hit.block_hash
                }) {
                    generic_rejection = Some((
                        "projectile report does not name the first tank block",
                        format!(
                            "reported {}:{}, first {first:?}",
                            hit.tank_guid, hit.block_hash
                        ),
                    ));
                    break 'prepare None;
                }
                generic_window = reported_shot_interval(
                    &weapon.config,
                    &self.config.combat,
                    garage,
                )
                .map(|interval| ((room_id, attacker, block.id), interval));
                attacker_pos = origin;
            }
            // A reported projectile can also reach a server-owned summon or
            // deployed turret; Game3020 names it through `tank_guid`.
            let Some(damage) = damage else {
                break 'prepare None;
            };
            // `damage_vs_building` is its own recovered column. A weapon
            // without it has no number to apply to a summon, deployed turret
            // or builder cell, so the module value must not stand in for it.
            let building_damage = equipped_weapon
                .as_ref()
                .and_then(|weapon| self.config.combat.weapon_damage(weapon.weapon_type_id))
                .and_then(|damage| damage.damage_vs_building);
            let placed_item = target_ticket
                .is_none()
                .then_some(hit.tank_guid)
                .filter(|guid| room.bots.actor(*guid).is_none())
                .and_then(|guid| self.skill_placements.get(&room_id)?.get(guid));
            if let Some(item) = placed_item {
                if !item.accepts_report(room, attacker) {
                    return Ok(Vec::new());
                }
                if let Some(building_damage) = building_damage {
                    placed_target = Some((item.guid, building_damage));
                } else {
                    generic_rejection = Some((
                        "reported weapon has no recovered building damage",
                        format!("reported block type {}", hit.weapon_block_type),
                    ));
                }
                break 'prepare None;
            }
            let remote_weapon = remote_target.and(equipped.map(|block| block.id));
            Some((damage, action_type, attacker_pos, target_ticket, remote_weapon))
        };
        if let Some((guid, damage)) = placed_target {
            // A placed object is not a tank block, so its bullet key keeps the
            // target GUID with a zero block hash. The replay check used to run
            // only on the tank path, which let one projectile body drain a
            // summon or turret again on every retransmission.
            let accepted = {
                let room = self
                    .rooms
                    .get_mut(room_id)
                    .ok_or(IdentityError::WrongPhase)?;
                room.accept_bullet(attacker, hit.bullet_guid, guid, 0)
            };
            if !accepted {
                return Ok(Vec::new());
            }
            if let Some(placed_hit) = self
                .skill_placements
                .get_mut(&room_id)
                .and_then(|placed| placed.hit(guid, damage))
            {
                placed_frames = placed_report_frames(&placed_hit);
            }
        }
        if let Some((reason, detail)) = hand_gun_note {
            // Hand-gun reports share the 3049 diagnostic set. The key includes
            // the block type, and a block type resolves to one weapon family.
            let key = (room_id, attacker, hit.weapon_block_type, reason);
            if self.auto_gun_notes.insert(key) {
                eprintln!("hand gun hit accepted with skipped check: {reason} ({detail})");
            }
        }
        if let Some((reason, detail)) = hand_gun_rejection {
            let key = (room_id, attacker, hit.weapon_block_type, reason);
            if self.auto_gun_notes.insert(key) {
                eprintln!("hand gun hit not settled: {reason} ({detail})");
            }
            return Ok(Vec::new());
        }
        if let Some((reason, detail)) = generic_rejection {
            let key = (room_id, attacker, hit.weapon_block_type, reason);
            if self.auto_gun_notes.insert(key) {
                eprintln!("projectile hit not settled: {reason} ({detail})");
            }
            return Ok(Vec::new());
        }
        let mut sender_frames = Vec::new();
        if !placed_frames.is_empty() {
            let recipients: Vec<_> = self
                .rooms
                .get(room_id)
                .map(|room| {
                    room.members
                        .iter()
                        .filter(|(ticket, member)| {
                            member.entered
                                && **ticket != game.ticket
                                && self
                                    .game_sessions
                                    .get(*ticket)
                                    .is_some_and(Option::is_some)
                        })
                        .map(|(ticket, _)| *ticket)
                        .collect()
                })
                .unwrap_or_default();
            for ticket in recipients {
                self.deliver(ticket, placed_frames.clone())?;
            }
            sender_frames.extend(placed_frames.into_iter().map(encoded_response));
        }
        let Some((damage, action_type, attacker_pos, target_ticket, remote_weapon)) = prepared else {
            return Ok(sender_frames);
        };
        let now = Instant::now();
        let shot_window = hand_gun_window.or(generic_window);
        if let Some((key, interval)) = shot_window
            && self.reported_last_hit.get(&key)
                .is_some_and(|last| now.duration_since(*last).as_secs_f32() < interval)
        {
            return Ok(Vec::new());
        }
        if let Some(weapon) = remote_weapon {
            let room = self.rooms.get_mut(room_id).ok_or(IdentityError::WrongPhase)?;
            if !room.accept_bullet(attacker, hit.bullet_guid, hit.tank_guid, hit.block_hash) {
                return Ok(Vec::new());
            }
            let Some(applied) = self.remote_bombs.settle_validated_player_hit(
                room_id, room, self.mode_matches.get(&room_id), game, weapon,
                (hit.tank_guid, hit.block_hash), &self.config.combat, now,
            ) else {
                return Ok(Vec::new());
            };
            if let Some((key, _)) = shot_window {
                self.reported_last_hit.insert(key, now);
            }
            for frame in applied.frames {
                self.broadcast_room(room_id, frame.clone(), Some(game.ticket))?;
                sender_frames.push(encoded_response(frame));
            }
            return Ok(sender_frames);
        }
        let hit = {
            let room = self
                .rooms
                .get_mut(room_id)
                .ok_or(IdentityError::WrongPhase)?;
            if !room.accept_bullet(attacker, hit.bullet_guid, hit.tank_guid, hit.block_hash) {
                return Ok(Vec::new());
            }
            let break_core = mode_active
                || !room.infinite.as_ref().is_some_and(|rules| {
                    rules.phase() == crate::arena_infinite::ArenaPhase::Running
                });
            let outcome = match target_ticket {
                Some(ticket) => room.resolve_member_hit(
                    ticket,
                    hit.block_hash,
                    damage,
                    &action_type,
                    attacker,
                    attacker_pos,
                    break_core,
                    &self.config.combat,
                ),
                None => room.resolve_bot_hit_from(
                    attacker,
                    hit.tank_guid,
                    hit.block_hash,
                    damage,
                    &action_type,
                    break_core,
                    &self.config.combat,
                ),
            };
            let Some(outcome) = outcome else {
                return Ok(Vec::new());
            };
            Some((
                outcome,
                crate::arena_infinite::DamageSource::shot_by(attacker, hit.weapon_block_type),
                unix_millis()? as f64 / 1000.0,
            ))
        };
        if let Some((key, _)) = shot_window {
            self.reported_last_hit.insert(key, now);
        }
        let Some(hit) = hit else {
            return Ok(Vec::new());
        };
        let applied = self.room_hit_tick(room_id, hit.0, hit.1, hit.2)?;
        self.apply_arena_tick(room_id, Some(game.ticket), applied)
    }

    /// Game3023 `s_bullet_hit_shield`: the client names the tank block its
    /// projectile reached (`tank_guid`, `block_guid`) but sends no bullet id.
    /// The block GUID is enough for the original HP settlement, so this hits
    /// the named block exactly once per report.
    pub(super) fn game_bullet_hit_shield(
        &mut self,
        game: &GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        use crate::arena::combat::EquipmentControl;
        let hit = crate::arena::combat::decode_shield_hit(payload)
            .map_err(|_| IdentityError::Protocol)?;
        let Some(room_id) = game.arena else {
            return Ok(Vec::new());
        };
        if game.leaving_arena {
            return Ok(Vec::new());
        }
        if self
            .mode_matches
            .get(&room_id)
            .is_some_and(|mode| !mode.weapons_allowed())
        {
            return Ok(Vec::new());
        }
        let attacker = game.player.get() as u64;
        if hit.tank_guid == 0
            || hit.tank_guid == attacker
            || hit.block_guid == 0
            || crate::arena::combat::missile_action::is_player_guided(hit.weapon_block_type)
            || crate::arena::combat::room_settles_player_projectile_damage(hit.weapon_block_type)
            || hit.weapon_block_type == crate::arena::combat::charge_ray_runtime::WEAPON_TYPE
            || hit.weapon_block_type == identity_piercing_ray_3104010::WEAPON_TYPE
            || identity_stage_gatling::owns(game, hit.weapon_block_type)
        {
            return Ok(Vec::new());
        }
        if self
            .mode_matches
            .get(&room_id)
            .is_some_and(modes::ModeMatch::is_preparing_capture)
        {
            return Ok(Vec::new());
        }
        let mode_ended = self
            .mode_matches
            .get(&room_id)
            .is_some_and(modes::ModeMatch::is_ended);
        let hit = {
            let room = self
                .rooms
                .get_mut(room_id)
                .ok_or(IdentityError::WrongPhase)?;
            if room
                .infinite
                .as_ref()
                .is_some_and(|rules| rules.phase() == crate::arena_infinite::ArenaPhase::Ended)
                || mode_ended
            {
                return Ok(Vec::new());
            }
            let member = room
                .members
                .get(&game.ticket)
                .ok_or(IdentityError::WrongPhase)?;
            if !member.entered
                || member.participation != crate::arena::Participation::Combat
                || member.dismantled
            {
                return Ok(Vec::new());
            }
            if room.has_spec_perm(attacker, crate::combat_status::COMBAT_SPEC_INVISIBLE) {
                return Ok(Vec::new());
            }
            let garage = crate::blueprints::garage_mode(member.plan.id);
            let weapon_block = member
                .plan
                .plan
                .iter()
                .find(|block| {
                    block.block_type == hit.weapon_block_type
                        && <[i16; 3]>::try_from(block.position.as_slice())
                            .is_ok_and(|grid| {
                                crate::arena::combat::grid_position_key(grid)
                                    == hit.weapon_hash
                            })
                });
            let weapon = weapon_block.and_then(|block| {
                self.config
                    .combat
                    .weapon(garage, block, EquipmentControl::Player)
            });
            let held_gatling_key = weapon_block
                .filter(|_| {
                    weapon
                        .as_ref()
                        .is_some_and(|weapon| {
                            weapon.config.weapon_component.as_deref() == Some("weapon_gatlin")
                        })
                })
                .map(|block| (room_id, attacker, block.id));
            if weapon.as_ref().is_some_and(|weapon| {
                crate::arena::combat::skill_emitter::manages(weapon.weapon_type_id)
                    || crate::arena::combat::emp_trap::venture::manages(hit.weapon_block_type, weapon.weapon_type_id)
                    || identity_airdefence::manages(hit.weapon_block_type, weapon.weapon_type_id)
                    || crate::arena::combat::balloon_bomb::manages(
                        hit.weapon_block_type,
                        weapon.weapon_type_id,
                    )
            }) {
                return Ok(Vec::new());
            }
            let emitter_matches = std::str::from_utf8(&hit.emitter_type)
                .ok()
                .is_some_and(|name| {
                    weapon.as_ref().is_some_and(|weapon| {
                        shield_emitter_matches(
                            name,
                            weapon.weapon_type_id,
                            hit.weapon_block_type,
                        )
                    })
                });
            if !emitter_matches {
                return Ok(Vec::new());
            }
            // Game3023 settles the independent `shield` attribute, never block
            // HP. Only the recovered shield columns count: `attr_subshield_*`
            // (`shield_damage`) or the weapon table's `damage_vs_shield`. The
            // generic `weapon_damage`/`DAMAGE_4020` fallback is HP damage and
            // must not leak into the pool.
            let pool_damage = self
                .config
                .combat
                .shield_damage_for_action(&hit.emitter_type)
                .or_else(|| {
                    weapon.as_ref().and_then(|weapon| {
                        self.config
                            .combat
                            .weapon_damage(weapon.weapon_type_id)
                            .and_then(|damage| damage.damage_vs_shield)
                    })
                });
            let Some(pool_damage) = pool_damage.filter(|damage| *damage > 0) else {
                return Ok(Vec::new());
            };
            let hit_interval = weapon.as_ref().and_then(|weapon| {
                reported_shot_interval(&weapon.config, &self.config.combat, garage)
            });
            let attacker_pos = member.snapshot.pos;
            let now = Instant::now();
            if let Some(key) = held_gatling_key
                && self
                    .held_gatling_last_hit
                    .get(&key)
                    .is_some_and(|last| {
                        now.duration_since(*last).as_secs_f32()
                            < identity_gatling::SHOT_INTERVAL
                    })
            {
                return Ok(Vec::new());
            }
            let Some(block) = weapon_block else { return Ok(Vec::new()) };
            let window_key = (room_id, attacker, block.id);
            if let Some(interval) = hit_interval
                && self
                    .reported_last_hit
                    .get(&window_key)
                    .is_some_and(|last| now.duration_since(*last).as_secs_f32() < interval)
            {
                return Ok(Vec::new());
            }
            let target_ticket = room
                .members
                .iter()
                .find(|(_, member)| member.player.id.get() as u64 == hit.tank_guid)
                .map(|(ticket, _)| *ticket);
            // A shield report is still a hostile hit: dead competitors and
            // same-team tanks must not drain an ordinary shield pool.
            if !crate::arena::combat::hitscan::targetable_enemy(room, attacker, hit.tank_guid) {
                return Ok(Vec::new());
            }
            // `ult_shield_actions` carries no `attr_subshield_*` and no
            // block-damage action, so a Game3023 against the 3307010 barrier
            // neither drains energy nor lowers the block's HP. Only the
            // `海王盾` family settles damage.
            let block_hash = match target_ticket {
                Some(ticket) => room.members[&ticket]
                    .health
                    .iter()
                    .find(|(_, block)| block.block_guid == hit.block_guid)
                    .filter(|(_, block)| {
                        crate::arena::combat::is_shield_block(block.block_type)
                            && !crate::arena::combat::is_ult_shield_block(block.block_type)
                            && crate::combat_shield::ordinary_shield_capacity(block.block_type)
                                .is_some()
                    })
                    .map(|(hash, _)| *hash),
                None => room.bots.health(hit.tank_guid).and_then(|health| {
                    health
                        .iter()
                        .find(|(_, block)| block.block_guid == hit.block_guid)
                        .filter(|(_, block)| {
                            crate::arena::combat::is_shield_block(block.block_type)
                                && !crate::arena::combat::is_ult_shield_block(block.block_type)
                                && crate::combat_shield::ordinary_shield_capacity(block.block_type)
                                    .is_some()
                        })
                        .map(|(hash, _)| *hash)
                }),
            };
            let Some(block_hash) = block_hash.filter(|block_hash| {
                shield_hit_preflight(
                    room,
                    attacker_pos,
                    hit.tank_guid,
                    *block_hash,
                    weapon
                        .as_ref()
                        .and_then(|weapon| skill_scene_range(weapon.config.max_distance)),
                )
            }) else {
                return Ok(Vec::new());
            };
            // The shared routed settlement owns the `IMMUTE`, revive and
            // creative-duel gates; `room_hit_tick` owns reveal/cancel-repair.
            let outcome = match target_ticket {
                Some(ticket) => room.resolve_member_shield_hit(
                    ticket,
                    block_hash,
                    pool_damage,
                    &hit.emitter_type,
                    attacker,
                    attacker_pos,
                    &self.config.combat,
                ),
                None => room.resolve_bot_shield_hit(
                    attacker,
                    hit.tank_guid,
                    block_hash,
                    pool_damage,
                    &hit.emitter_type,
                    &self.config.combat,
                ),
            };
            let Some(outcome) = outcome else {
                return Ok(Vec::new());
            };
            self.reported_last_hit.insert(window_key, now);
            if let Some(key) = held_gatling_key {
                self.held_gatling_last_hit.insert(key, now);
            }
            Some((
                outcome,
                crate::arena_infinite::DamageSource::shot_by(attacker, hit.weapon_block_type),
                unix_millis()? as f64 / 1000.0,
            ))
        };
        let Some((outcome, source, hit_at)) = hit else {
            return Ok(Vec::new());
        };
        let applied = self.room_hit_tick(room_id, outcome, source, hit_at)?;
        self.apply_arena_tick(room_id, Some(game.ticket), applied)
    }

    /// Game3049 `s_auto_gun_hit_target`: the native auto gun
    /// (`weapon_auto_shoot` / `weapon_big_auto_gun`) reports the block its
    /// turret hit. Without this branch the private server dropped every turret
    /// hit, so auto guns looked silent in a match. Settlement mirrors Game3020
    /// and observers get Game373 `c_auto_gun_performance`.
    pub(super) fn game_auto_gun_hit(
        &mut self,
        game: &GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        use crate::arena::combat::EquipmentControl;
        let Some(hit) = decode_auto_gun_hit(payload) else {
            eprintln!("auto gun hit ignored: undecodable report");
            return Ok(Vec::new());
        };
        let AutoGunHit {
            block_guid,
            weapon_block_type,
            hit_tank,
            hit_block_hash,
            is_shield,
        } = hit;
        let Some(room_id) = game.arena else {
            return Ok(Vec::new());
        };
        if game.leaving_arena || hit_tank == 0 {
            return Ok(Vec::new());
        }
        if self
            .mode_matches
            .get(&room_id)
            .is_some_and(|mode| !mode.weapons_allowed())
        {
            return Ok(Vec::new());
        }
        if self
            .mode_matches
            .get(&room_id)
            .is_some_and(modes::ModeMatch::is_preparing_capture)
        {
            return Ok(Vec::new());
        }
        let attacker = game.player.get() as u64;
        if hit_tank == attacker {
            return Ok(Vec::new());
        }
        // Native shield/hull flags occupy the top bits of the uint64 field;
        // only the 30-bit grid position is a health-map key.
        let block_hash =
            (hit_block_hash as u32) & crate::arena::combat::BLOCK_POSITION_MASK;
        let mode_ended = self
            .mode_matches
            .get(&room_id)
            .is_some_and(modes::ModeMatch::is_ended);

        let mut rejection: Option<(&'static str, String)> = None;
        let mut note: Option<(&'static str, String)> = None;
        let prepared = 'prepare: {
            let room = self
                .rooms
                .get(room_id)
                .ok_or(IdentityError::WrongPhase)?;
            if room
                .infinite
                .as_ref()
                .is_some_and(|rules| rules.phase() == crate::arena_infinite::ArenaPhase::Ended)
                || mode_ended
            {
                return Ok(Vec::new());
            }
            let member = room
                .members
                .get(&game.ticket)
                .ok_or(IdentityError::WrongPhase)?;
            if !member.entered
                || member.participation != crate::arena::Participation::Combat
                || member.dismantled
            {
                return Ok(Vec::new());
            }
            let Some(block) = reported_weapon(
                &member.plan, weapon_block_type, |block| block.id == block_guid,
            )
            else {
                rejection = Some((
                    "attacker has no equipped block of the reported type",
                    format!("reported block type {weapon_block_type}"),
                ));
                break 'prepare None;
            };
            let garage = crate::blueprints::garage_mode(member.plan.id);
            let Some(weapon) = self
                .config
                .combat
                .weapon(garage, block, EquipmentControl::Player)
            else {
                rejection = Some((
                    "reported block has no recovered weapon row",
                    format!("reported block type {weapon_block_type}"),
                ));
                break 'prepare None;
            };
            if !crate::arena::combat::is_auto_gun_skill(&weapon.config) {
                rejection = Some((
                    "reported block is not an auto gun",
                    format!(
                        "block {} resolves to skill {:?}",
                        weapon_block_type,
                        weapon.config.skill_type.as_deref()
                    ),
                ));
                break 'prepare None;
            }
            if room.has_spec_perm(
                attacker,
                crate::combat_status::COMBAT_SPEC_CANT_AUTO_SHOOT,
            ) || room.has_spec_perm(attacker, crate::combat_status::COMBAT_SPEC_INVISIBLE)
                || room.has_spec_perm(attacker, crate::combat_status::COMBAT_SPEC_LOCK_BAN)
            {
                rejection = Some((
                    "auto gun is disabled by the attacker's active buff",
                    format!("attacker {attacker}"),
                ));
                break 'prepare None;
            }
            let Some(range) = skill_scene_range(weapon.config.max_distance)
                .or_else(|| (weapon_block_type == 4020).then_some(AUTO_GUN_MAX_DISTANCE_4020))
            else {
                rejection = Some((
                    "auto gun has no recovered max_distance",
                    format!("block {weapon_block_type}"),
                ));
                break 'prepare None;
            };
            let (target_center, target_ticket, target_block) = if let Some(target) = room
                .members
                .values()
                .find(|member| member.player.id.get() as u64 == hit_tank)
            {
                let Some(target_block) = target.health.get(&block_hash).cloned() else {
                    return Ok(Vec::new());
                };
                if !target.entered
                    || target.participation != crate::arena::Participation::Combat
                {
                    return Ok(Vec::new());
                }
                (
                    room.target_block_center(hit_tank, block_hash).ok_or(IdentityError::WrongPhase)?,
                    room.members
                        .iter()
                        .find(|(_, member)| member.player.id.get() as u64 == hit_tank)
                        .map(|(ticket, _)| *ticket),
                    target_block,
                )
            } else if let Some(target) = room.bots.actor(hit_tank) {
                let Some(target_block) = room
                    .bots
                    .health(hit_tank)
                    .and_then(|health| health.get(&block_hash).cloned())
                else {
                    return Ok(Vec::new());
                };
                (
                    crate::arena::volley::block_world_position(target.snapshot(), block_hash),
                    None,
                    target_block,
                )
            } else {
                return Ok(Vec::new());
            };
            if !crate::arena::combat::hitscan::targetable_enemy(room, attacker, hit_tank) {
                rejection = Some((
                    "auto-gun target is not an alive enemy",
                    format!("target {hit_tank}"),
                ));
                break 'prepare None;
            }
            if room.has_spec_perm(
                hit_tank,
                crate::combat_status::COMBAT_SPEC_LOCK_FREE,
            ) || room.has_spec_perm(hit_tank, crate::combat_status::COMBAT_SPEC_INVISIBLE)
            {
                rejection = Some((
                    "auto gun target is not lockable",
                    format!("target {hit_tank}"),
                ));
                break 'prepare None;
            }
            let origin = match <[i16; 3]>::try_from(block.position.as_slice()) {
                Ok(grid) => room.target_block_center(
                    attacker, crate::arena::combat::grid_position_key(grid),
                ).unwrap_or(member.snapshot.pos),
                Err(_) => member.snapshot.pos,
            };
            match crate::arena::combat::hitscan::auto_gun_path(room, origin, target_center, range) {
                Ok(diagnostic) => note = diagnostic,
                Err(reason) => {
                    rejection = Some(reason);
                    break 'prepare None;
                }
            }
            let exposed = room.generator_exposed(hit_tank, block_hash, target_block.block_type);
            let target_is_shield = !exposed
                && crate::arena::combat::is_shield_block(target_block.block_type);
            if !exposed && crate::arena::combat::is_ult_shield_block(target_block.block_type) {
                rejection = Some((
                    "ult shield absorbs the auto-gun hit without block damage",
                    format!("block_type={}", target_block.block_type),
                ));
                break 'prepare None;
            }
            if is_shield && !target_is_shield {
                rejection = Some((
                    "auto-gun shield flag does not match the target block",
                    format!(
                        "is_shield={is_shield} block_type={}",
                        target_block.block_type
                    ),
                ));
                break 'prepare None;
            }
            // An exposed generator is a hull target. It must be positively
            // identified as the first block, not just named by the client.
            let first = (!target_is_shield).then(|| {
                crate::arena::combat::hitscan::first_block_along(
                    room, attacker, origin, target_center, range,
                )
            }).flatten();
            if exposed && first.is_none() {
                break 'prepare None;
            }
            if let Some(first) = first
                && (first.target != hit_tank || first.block_hash != block_hash)
            {
                rejection = Some((
                    "auto-gun report does not name the first tank block",
                    format!(
                        "reported {}:{block_hash}, first {}:{}",
                        hit_tank, first.target, first.block_hash
                    ),
                ));
                break 'prepare None;
            }
            let damage_action = self
                .config
                .combat
                .damage_action_id(weapon.weapon_type_id)
                .or_else(|| self.config.combat.damage_action_id(weapon_block_type))
                .unwrap_or("damage_4020");
            // A shield target consumes only the recovered shield columns; the
            // `DAMAGE_4020` compatibility fallback is HP damage and must not
            // reach the pool. The action row resolves the server-performed
            // emitter first (`damage_1062 -> fake_raycast_emit_1062 = 330`);
            // the weapon-level column stays as the older fallback. A shield
            // hit with no recovered shield damage is rejected instead of being
            // turned into hull damage.
            let pool_damage = if target_is_shield {
                let Some(damage) = self
                    .config
                    .combat
                    .shield_damage_for_action(damage_action.as_bytes())
                    .or_else(|| {
                        self.config
                            .combat
                            .shield_damage(weapon.weapon_type_id)
                    })
                    .or_else(|| {
                        self.config
                            .combat
                            .weapon_damage(weapon.weapon_type_id)
                            .and_then(|damage| damage.damage_vs_shield)
                    })
                    .filter(|damage| *damage > 0)
                else {
                    rejection = Some((
                        "auto-gun shield hit has no recovered shield damage",
                        format!("block {weapon_block_type}"),
                    ));
                    break 'prepare None;
                };
                Some(damage)
            } else {
                None
            };
            let damage = if target_is_shield {
                0
            } else {
                weapon
                    .config
                    .damage
                    .unwrap_or(crate::arena::combat::DAMAGE_4020)
            };
            Some((
                damage,
                pool_damage,
                damage_action.as_bytes().to_vec(),
                auto_gun_interval(&weapon.config, &self.config.combat, garage),
                block.id,
                origin,
                target_ticket,
            ))
        };
        if let Some((reason, detail)) = note {
            let key = (room_id, attacker, weapon_block_type, reason);
            if self.auto_gun_notes.insert(key) {
                eprintln!("auto gun hit accepted with skipped check: {reason} ({detail})");
            }
        }
        if let Some((reason, detail)) = rejection {
            let key = (room_id, attacker, weapon_block_type, reason);
            if self.auto_gun_notes.insert(key) {
                eprintln!("auto gun hit not settled: {reason} ({detail})");
            }
            return Ok(Vec::new());
        }
        let Some((damage, pool_damage, action_type, interval, gun, origin, target_ticket)) = prepared
        else {
            return Ok(Vec::new());
        };
        let now = Instant::now();
        let window_key = (room_id, attacker, gun);
        if self
            .reported_last_hit
            .get(&window_key)
            .is_some_and(|last| now.duration_since(*last).as_secs_f32() < interval)
        {
            return Ok(Vec::new());
        }
        let (hit, recipients) = {
            let room = self
                .rooms
                .get_mut(room_id)
                .ok_or(IdentityError::WrongPhase)?;
            if let Some(pool_damage) = pool_damage {
                // The routed shield settlement owns the `IMMUTE`, revive and
                // creative-duel gates; `room_hit_tick` owns reveal and
                // repair cancellation, so this path matches the HP path.
                let outcome = match target_ticket {
                    Some(ticket) => room.resolve_member_shield_hit(
                        ticket,
                        block_hash,
                        pool_damage,
                        &action_type,
                        attacker,
                        origin,
                        &self.config.combat,
                    ),
                    None => room.resolve_bot_shield_hit(
                        attacker,
                        hit_tank,
                        block_hash,
                        pool_damage,
                        &action_type,
                        &self.config.combat,
                    ),
                };
                let Some(outcome) = outcome else {
                    return Ok(Vec::new());
                };
                (
                    Some((
                        outcome,
                        crate::arena_infinite::DamageSource::shot_by(
                            attacker,
                            weapon_block_type,
                        ),
                        unix_millis()? as f64 / 1000.0,
                    )),
                    Vec::new(),
                )
            } else {
                let attacker_pos = origin;
                let rules_running = room.infinite.as_ref().is_some_and(|rules| {
                    rules.phase() == crate::arena_infinite::ArenaPhase::Running
                });
                let outcome = room.resolve_physical_hit(
                    target_ticket,
                    crate::arena::combat::hitscan::HitTarget { target: hit_tank, block_hash },
                    damage, &action_type, attacker, attacker_pos, !rules_running, &self.config.combat,
                );
                let Some(outcome) = outcome else {
                    return Ok(Vec::new());
                };
                let applied = (
                    outcome,
                    crate::arena_infinite::DamageSource::shot_by(attacker, weapon_block_type),
                    unix_millis()? as f64 / 1000.0,
                );
                let recipients: Vec<_> = room
                    .members
                    .iter()
                    .filter(|(ticket, member)| {
                        **ticket != game.ticket
                            && member.entered
                            && member.participation == crate::arena::Participation::Combat
                    })
                    .map(|(ticket, _)| *ticket)
                    .collect();
                (Some(applied), recipients)
            }
        };
        self.reported_last_hit.insert(window_key, now);
        let performance = crate::arena_messages::auto_gun_performance(
            attacker,
            hit_tank,
            hit_block_hash,
            is_shield,
        );
        for ticket in recipients {
            self.deliver(ticket, vec![performance.clone()])?;
        }
        let Some(hit) = hit else {
            return Ok(Vec::new());
        };
        let applied = self.room_hit_tick(room_id, hit.0, hit.1, hit.2)?;
        self.apply_arena_tick(room_id, Some(game.ticket), applied)
    }
}
