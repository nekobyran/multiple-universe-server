//! Room-authoritative rotary input and private-client state.

use super::*;
use crate::arena::rotary::{RotaryAssembly, RotaryPose, RotaryRuntime};
use crate::trial_messages::BlueprintData;
use serde_json::{Value, json};

const SCOPE: &str = "astracraft.private.v1";
const UPDATE_INTERVAL: f64 = 0.1;
pub(super) const ROTARY_DISABLED_MESSAGE: &str = "转轴模组未启用";

pub(crate) struct RotaryVehicle {
    plan: BlueprintData,
    runtime: Option<RotaryRuntime>,
    error: Option<String>,
    pressed: BTreeSet<u8>,
    detached: BTreeMap<u64, RotaryPose>,
    poses: BTreeMap<u32, RotaryPose>,
    last_broadcast: f64,
    dirty: bool,
}

impl RotaryVehicle {
    fn new(plan: BlueprintData, now: f64) -> Self {
        let assembly = RotaryAssembly::from_blueprint(&plan);
        let (runtime, error) = match assembly {
            Ok(assembly) => (Some(RotaryRuntime::new(assembly, now)), None),
            Err(error) => {
                eprintln!("rotary assembly unavailable: {error}");
                (None, Some(error))
            }
        };
        let mut vehicle = Self {
            plan,
            runtime,
            error,
            pressed: BTreeSet::new(),
            detached: BTreeMap::new(),
            poses: BTreeMap::new(),
            last_broadcast: now,
            dirty: true,
        };
        vehicle.update_poses();
        vehicle
    }

    fn update_poses(&mut self) {
        self.poses.clear();
        for pose in self.detached.values().cloned().chain(
            self.runtime.iter().flat_map(RotaryRuntime::poses),
        ) {
            self.poses.insert(
                crate::arena::combat::grid_position_key(pose.initial_position),
                pose,
            );
        }
    }

    fn advance(&mut self, now: f64) -> Result<(), String> {
        if let Some(runtime) = &mut self.runtime {
            runtime.advance(now)?;
        }
        self.update_poses();
        Ok(())
    }

    fn reconfigure(&mut self, plan: BlueprintData, now: f64) -> Result<(), String> {
        if self.plan.id != plan.id {
            *self = Self::new(plan, now);
            return Ok(());
        }
        let assembly = RotaryAssembly::from_blueprint(&plan);
        match (assembly, self.runtime.as_mut()) {
            (Ok(assembly), Some(runtime)) => {
                let detached = runtime.rebuild(assembly, now)?;
                let live: BTreeSet<u64> = plan.plan.iter().map(|block| block.id).collect();
                self.detached.retain(|guid, _| live.contains(guid));
                for pose in detached {
                    if live.contains(&pose.guid) {
                        self.detached.insert(pose.guid, pose);
                    }
                }
                for pose in runtime.poses() {
                    self.detached.remove(&pose.guid);
                }
                self.pressed.retain(|button| runtime.assembly.drivers.values()
                    .any(|driver| driver.buttons.contains(button) && !driver.blocked));
                self.error = None;
            }
            (Ok(assembly), None) => {
                self.runtime = Some(RotaryRuntime::new(assembly, now));
                self.detached.clear();
                self.pressed.clear();
                self.error = None;
            }
            (Err(error), _) => {
                eprintln!("rotary assembly unavailable: {error}");
                self.runtime = None;
                self.pressed.clear();
                self.detached.clear();
                self.error = Some(error);
            }
        }
        self.plan = plan;
        self.update_poses();
        self.dirty = true;
        Ok(())
    }

    fn moving(&self) -> bool {
        self.runtime.as_ref().is_some_and(|runtime| {
            runtime.snapshot().iter().any(|axis| axis.moving)
        })
    }

    fn set_button(&mut self, button: u8, pressed: bool, now: f64) -> Result<(), String> {
        let Some(runtime) = self.runtime.as_mut() else {
            return Err(self.error.clone().unwrap_or_else(|| "转轴状态不可用".to_owned()));
        };
        runtime.set_button(button, pressed, now)?;
        if pressed {
            self.pressed.insert(button);
        } else {
            self.pressed.remove(&button);
        }
        self.update_poses();
        self.dirty = true;
        Ok(())
    }

    fn stop(&mut self, now: f64) -> Result<(), String> {
        let buttons: Vec<_> = self.pressed.iter().copied().collect();
        for button in buttons {
            self.set_button(button, false, now)?;
        }
        Ok(())
    }

    pub(crate) fn block_world_position(
        &self,
        snapshot: crate::client_gameplay::ClientSnapshot,
        block_hash: u32,
    ) -> Option<[f32; 3]> {
        let pose = self.poses.get(&block_hash)?;
        Some(crate::arena::volley::local_world_position(
            snapshot,
            pose.position.map(|value| value * crate::arena::volley::BLOCK_SIZE),
        ))
    }

    pub(crate) fn local_pose(&self, position: [i16; 3]) -> Option<([f32; 3], [f32; 4])> {
        self.poses.get(&crate::arena::combat::grid_position_key(position))
            .map(|pose| (pose.position, pose.delta_rotation))
    }

    fn body(&self, guid: u64, now: f64) -> Result<Vec<u8>, IdentityError> {
        let axes: Vec<_> = self.runtime.iter().flat_map(RotaryRuntime::snapshot).map(|axis| {
            let direction = self.runtime.as_ref()
                .and_then(|runtime| runtime.assembly.drivers.get(&axis.axis_guid))
                .map(|driver| driver.axis);
            json!({
                "initial": axis.initial_position,
                "axis": direction,
                "angle_rad": axis.angle_rad,
                "moving": axis.moving,
            })
        }).collect();
        let blocks: Vec<_> = self.poses.values().map(|pose| {
            let driver = self.runtime.as_ref().and_then(|runtime| {
                runtime.assembly.drivers.values()
                    .find(|driver| !driver.blocked && driver.members.contains(&pose.guid))
            });
            json!({
                "initial": pose.initial_position,
                "position": pose.position,
                "delta_rotation": pose.delta_rotation,
                "driver_initial": driver.map(|driver| driver.initial_position),
            })
        }).collect();
        let event = json!({
            "__astracraft_private__": {
                "event": "rotary_state",
                "protocol": crate::arena::rotary::ROTARY_PROTOCOL,
                "tank_guid": guid.to_string(),
                "server_tick_ms": (now * 1000.0) as u64,
                "axes": axes,
                "blocks": blocks,
                "error": self.error,
            }
        });
        crate::social_messages::encode_player_data(&event.to_string())
            .map_err(|_| IdentityError::Protocol)
    }
}

pub(super) fn is_rotary_request(text: &str) -> bool {
    serde_json::from_str::<Value>(text).ok().is_some_and(|value| {
        value.get("scope").and_then(Value::as_str) == Some(SCOPE)
            && matches!(value.get("op").and_then(Value::as_str),
                Some("rotary_input" | "rotary_capabilities" | "rotary_snapshot_get"))
    })
}

pub(super) fn has_rotary(plan: &BlueprintData) -> bool {
    plan.plan.iter().any(|block| matches!(block.block_type, 61001..=61003))
}

pub(super) fn has_static_rotary(plan: &crate::trial_messages::StaticBlueprintData) -> bool {
    plan.plan.iter().any(|block| matches!(block.block_type, 61001..=61003))
}

fn room_time(room: &crate::arena::ArenaRoom, now: Instant) -> f64 {
    now.saturating_duration_since(room.physics_epoch).as_secs_f64()
}

fn refresh_room(room: &mut crate::arena::ArenaRoom, now: Instant) -> Result<(), String> {
    let seconds = room_time(room, now);
    let plans: Vec<_> = room.members.iter()
        .filter(|(_, member)| member.entered && !member.dismantled
            && member.participation == crate::arena::Participation::Combat
            && has_rotary(&member.plan))
        .map(|(&ticket, member)| (ticket, member.plan.clone()))
        .collect();
    let present: BTreeSet<_> = plans.iter().map(|(ticket, _)| *ticket).collect();
    room.rotary.retain(|ticket, _| present.contains(ticket));
    for (ticket, plan) in plans {
        let vehicle = room.rotary.entry(ticket)
            .or_insert_with(|| RotaryVehicle::new(plan.clone(), seconds));
        if vehicle.plan != plan {
            vehicle.reconfigure(plan, seconds)?;
        }
        vehicle.advance(seconds)?;
    }
    Ok(())
}

pub(super) fn rotary_error(message: &str) -> Result<ClearFrame, IdentityError> {
    let event = json!({"__astracraft_private__": {"event": "error", "message": message}});
    Ok(encoded_response(
        crate::social_messages::encode_player_data(&event.to_string())
            .map_err(|_| IdentityError::Protocol)?,
    ))
}

/// `compatible` only compares the client protocol. `enabled` is the live
/// server switch; unmanaged legacy configs keep it true.
fn rotary_capabilities_event(client_protocol: Option<u32>, enabled: bool) -> Value {
    json!({"__astracraft_private__": {
        "event": "rotary_capabilities",
        "protocol": crate::arena::rotary::ROTARY_PROTOCOL,
        "compatible": client_protocol == Some(crate::arena::rotary::ROTARY_PROTOCOL),
        "enabled": enabled,
    }})
}

fn stop_disabled_vehicles<'a>(
    vehicles: impl Iterator<Item = &'a mut RotaryVehicle>,
    seconds: f64,
) -> Result<(), String> {
    for vehicle in vehicles {
        if vehicle.moving() {
            vehicle.stop(seconds)?;
        }
    }
    Ok(())
}

impl IdentityCore {
    pub(super) fn rotary_enabled(&self) -> bool {
        self.rotary_switch
            .as_ref()
            .is_none_or(crate::workbench_mods::RotarySwitch::enabled)
    }

    pub(super) fn rotary_room_compatible(
        &self,
        room_id: crate::arena::RoomId,
        ticket: crate::arena::MemberId,
        replacement: Option<bool>,
    ) -> Result<bool, IdentityError> {
        let room = self.rooms.get(room_id).ok_or(IdentityError::WrongPhase)?;
        let needs_rotary = room.members.iter().any(|(member_ticket, member)| {
            if *member_ticket == ticket {
                replacement.unwrap_or_else(|| has_rotary(&member.plan))
            } else {
                has_rotary(&member.plan)
            }
        });
        if !needs_rotary {
            return Ok(true);
        }
        if !room.members.keys().all(|member_ticket| {
            self.rotary_capabilities.get(member_ticket)
                == Some(&crate::arena::rotary::ROTARY_PROTOCOL)
        }) {
            return Ok(false);
        }
        if let (Some(lobby_id), Some(lobby)) = (room.lobby_room_id(), self.lobby.as_ref())
            && let Some(snapshot) = lobby.snapshot(lobby_id).map_err(IdentityError::Store)?
        {
            for guid in snapshot.members.iter().chain(&snapshot.watchers) {
                let ticket = room.members.iter()
                    .find(|(_, member)| member.player.id.get() as u64 == *guid)
                    .map(|(ticket, _)| *ticket)
                    .or_else(|| self.game_sessions.iter().find_map(|(ticket, session)| {
                        session.as_ref()
                            .filter(|game| game.player.get() as u64 == *guid)
                            .map(|_| *ticket)
                    }));
                if ticket.and_then(|ticket| self.rotary_capabilities.get(&ticket))
                    != Some(&crate::arena::rotary::ROTARY_PROTOCOL)
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub(super) fn rotary_lobby_compatible(
        &self,
        lobby_room_id: u64,
        ticket: crate::arena::MemberId,
    ) -> bool {
        let room_has_rotary = self.rooms.ids().into_iter().any(|room_id| {
            self.rooms.get(room_id).is_some_and(|room| {
                room.lobby_room_id() == Some(lobby_room_id)
                    && room.members.values().any(|member| has_rotary(&member.plan))
            })
        });
        !room_has_rotary || self.rotary_capabilities.get(&ticket)
            == Some(&crate::arena::rotary::ROTARY_PROTOCOL)
    }

    pub(super) fn game_rotary_request(
        &mut self,
        game: &GameSession,
        text: &str,
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let value: Value = serde_json::from_str(text).map_err(|_| IdentityError::Protocol)?;
        if value.get("op").and_then(Value::as_str) == Some("rotary_capabilities") {
            let version = value.get("protocol").and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            if let Some(version) = version {
                self.rotary_capabilities.insert(game.ticket, version);
            } else {
                self.rotary_capabilities.remove(&game.ticket);
            }
            let enabled = self.rotary_enabled();
            let event = rotary_capabilities_event(version, enabled);
            let mut frames = vec![encoded_response(
                crate::social_messages::encode_player_data(&event.to_string())
                    .map_err(|_| IdentityError::Protocol)?,
            )];
            if enabled && version == Some(crate::arena::rotary::ROTARY_PROTOCOL) {
                let inventory = self.store.account_inventory(game.player).map_err(IdentityError::Store)?;
                let blocks = crate::players::module_catalog_ids(&inventory, &self.catalog);
                let bag: Vec<_> = blocks.iter().map(|&type_id| crate::trial_messages::ItemAmount {
                    type_id,
                    amount: 999,
                }).collect();
                frames.push(encoded_response(crate::trial_messages::encode_item_sync_bag(&bag)));
                frames.push(encoded_response(crate::economy_messages::encode_block_unlock_sync(&blocks)
                    .map_err(|_| IdentityError::Protocol)?));
            }
            return Ok(frames);
        }
        if value.get("op").and_then(Value::as_str) == Some("rotary_snapshot_get") {
            let Some(room_id) = game.arena else {
                return Ok(Vec::new());
            };
            return Ok(self.rotary_snapshot_frames(room_id, Instant::now())?
                .into_iter().map(encoded_response).collect());
        }
        let button = value.get("button").and_then(Value::as_u64)
            .and_then(|value| u8::try_from(value).ok());
        let pressed = value.get("pressed").and_then(Value::as_bool);
        let (Some(button), Some(pressed)) = (button, pressed) else {
            return Ok(vec![rotary_error("转轴技能输入无效")?]);
        };
        let Some(room_id) = game.arena else {
            return Ok(vec![rotary_error("当前不在对局中")?]);
        };
        if !self.rotary_enabled() {
            self.stop_rotary_input(room_id, game.ticket, Instant::now())?;
            return Ok(vec![rotary_error(ROTARY_DISABLED_MESSAGE)?]);
        }
        if !self.rotary_room_compatible(room_id, game.ticket, None)? {
            return Ok(vec![rotary_error("房间成员的转轴能力不兼容")?]);
        }
        let (body, recipients) = {
            let room = self.rooms.get_mut(room_id).ok_or(IdentityError::WrongPhase)?;
            refresh_room(room, Instant::now()).map_err(|error| {
                eprintln!("rotary room refresh failed: {error}");
                IdentityError::Protocol
            })?;
            let now = room_time(room, Instant::now());
            let Some(member) = room.members.get(&game.ticket) else {
                return Ok(vec![rotary_error("当前不在对局中")?]);
            };
            let guid = member.player.id.get() as u64;
            let Some(vehicle) = room.rotary.get_mut(&game.ticket) else {
                return Ok(vec![rotary_error("当前车辆没有可用转轴")?]);
            };
            if let Err(error) = vehicle.set_button(button, pressed, now) {
                return Ok(vec![rotary_error(&format!("转轴无法启动或停止：{error}"))?]);
            }
            let body = vehicle.body(guid, now)?;
            vehicle.last_broadcast = now;
            vehicle.dirty = false;
            let recipients = room.members.iter()
                .filter(|(ticket, member)| **ticket != game.ticket && member.entered)
                .map(|(ticket, _)| *ticket).collect::<Vec<_>>();
            (body, recipients)
        };
        for ticket in recipients {
            if self.game_sessions.get(&ticket).and_then(Option::as_ref)
                .is_some_and(|session| session.outbox.is_some())
            {
                self.deliver(ticket, vec![body.clone()])?;
            }
        }
        Ok(vec![encoded_response(body)])
    }

    pub(super) fn rotary_snapshot_frames(
        &mut self,
        room_id: crate::arena::RoomId,
        now: Instant,
    ) -> Result<Vec<Vec<u8>>, IdentityError> {
        let room = self.rooms.get_mut(room_id).ok_or(IdentityError::WrongPhase)?;
        refresh_room(room, now).map_err(|error| {
            eprintln!("rotary snapshot failed: {error}");
            IdentityError::Protocol
        })?;
        let seconds = room_time(room, now);
        room.rotary.iter().map(|(ticket, vehicle)| {
            let guid = room.members[ticket].player.id.get() as u64;
            vehicle.body(guid, seconds)
        }).collect()
    }

    pub(super) fn tick_room_rotary(&mut self, now: Instant) -> Result<(), IdentityError> {
        let sessions: BTreeSet<_> = self.game_sessions.keys().copied().collect();
        self.rotary_capabilities.retain(|ticket, _| sessions.contains(ticket));
        let has_rotary = self.rooms.ids().into_iter().any(|room_id| {
            self.rooms.get(room_id).is_some_and(|room| {
                !room.rotary.is_empty()
                    || room.members.values().any(|member| has_rotary(&member.plan))
            })
        });
        let rotary_enabled = !has_rotary || self.rotary_enabled();
        for room_id in self.rooms.ids() {
            let (bodies, recipients) = {
                let Some(room) = self.rooms.get_mut(room_id) else { continue };
                let seconds = room_time(room, now);
                if !rotary_enabled {
                    stop_disabled_vehicles(room.rotary.values_mut(), seconds).map_err(|error| {
                        eprintln!("rotary switch stop failed: {error}");
                        IdentityError::Protocol
                    })?;
                }
                refresh_room(room, now).map_err(|error| {
                    eprintln!("rotary room tick failed: {error}");
                    IdentityError::Protocol
                })?;
                let mut bodies = Vec::new();
                for (ticket, vehicle) in &mut room.rotary {
                    if vehicle.dirty || (vehicle.moving()
                        && seconds - vehicle.last_broadcast >= UPDATE_INTERVAL)
                    {
                        bodies.push(vehicle.body(room.members[ticket].player.id.get() as u64, seconds)?);
                        vehicle.last_broadcast = seconds;
                        vehicle.dirty = false;
                    }
                }
                let recipients = room.members.iter().filter(|(_, member)| member.entered)
                    .map(|(ticket, _)| *ticket).collect::<Vec<_>>();
                (bodies, recipients)
            };
            if bodies.is_empty() {
                continue;
            }
            for ticket in recipients {
                if self.game_sessions.get(&ticket).and_then(Option::as_ref)
                    .is_some_and(|session| session.outbox.is_some())
                {
                    self.deliver(ticket, bodies.clone())?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn stop_rotary_input(
        &mut self,
        room_id: crate::arena::RoomId,
        ticket: crate::arena::MemberId,
        now: Instant,
    ) -> Result<(), IdentityError> {
        let Some(room) = self.rooms.get_mut(room_id) else { return Ok(()) };
        let seconds = room_time(room, now);
        if let Some(vehicle) = room.rotary.get_mut(&ticket) {
            vehicle.stop(seconds).map_err(|error| {
                eprintln!("rotary input release failed: {error}");
                IdentityError::Protocol
            })?;
        }
        Ok(())
    }
}


