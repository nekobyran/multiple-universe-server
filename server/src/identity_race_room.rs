//! Native race-room creation, settings updates and race rule configuration.

use super::*;
use super::modes::race;

fn race_failure(message_id: u64) -> Vec<ClearFrame> {
    vec![encoded_response(
        crate::capture_spectator::encode_room_operation_failure(message_id),
    )]
}

fn read_room_settings(
    input: &mut Reader<'_>,
) -> Result<Vec<(String, String)>, IdentityError> {
    let count = input.count()?;
    if count > 32 {
        return Err(IdentityError::Protocol);
    }
    let mut settings = Vec::with_capacity(count);
    for _ in 0..count {
        let key = String::from_utf8_lossy(&input.string()?).into_owned();
        let value = String::from_utf8_lossy(&input.string()?).into_owned();
        settings.push((key, value));
    }
    Ok(settings)
}

fn read_ban_type_ids(input: &mut Reader<'_>) -> Result<Vec<u32>, IdentityError> {
    let count = input.count()?;
    if count > 128 {
        return Err(IdentityError::Protocol);
    }
    let mut bans = Vec::with_capacity(count);
    for _ in 0..count {
        bans.push(input.u32()?);
    }
    Ok(bans)
}

fn stored_circuit_id(settings: &[(String, String)]) -> Option<u64> {
    race::setting_value(settings, race::RACE_CIRCUIT_SETTING)?.parse().ok()
}

impl IdentityCore {
    /// Game4849 `s_create_race_room`. `circuit_type` and the recommendation
    /// fields are accepted from the native panel; the persisted circuit ID is
    /// the authoritative course source.
    pub(super) fn game_create_race_room(
        &mut self,
        game: &GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        if game.phase != Phase::GameConnected || game.arena.is_some() || game.trial.is_some() {
            return Err(IdentityError::WrongPhase);
        }
        let mut input = Reader::new(payload);
        let _circuit_type = input.u8()?;
        let circuit_id = input.u64()?;
        let max_player_num = input.u8()?;
        let requested_scene = input.u64()?;
        let mut room_settings = read_room_settings(&mut input)?;
        let ban_type_ids = read_ban_type_ids(&mut input)?;
        let _us_index = input.u8()?;
        let _us_tag = input.string()?;
        let _us_detail = input.string()?;
        input.finish()?;

        if max_player_num == 0 || max_player_num > 6 {
            return Ok(race_failure(4849));
        }
        if circuit_id != 0 {
            let Some(record) = self.load_party_record(circuit_id)? else {
                return Ok(race_failure(4849));
            };
            if race::validate_circuit(&record).is_err() {
                return Ok(race_failure(4849));
            }
        }
        if race::normalize_room_settings(race::RACE_CUSTOM_MATCH_TYPE, &mut room_settings).is_err()
        {
            return Ok(race_failure(4849));
        }
        room_settings.retain(|(key, _)| key != race::RACE_CIRCUIT_SETTING);
        room_settings.push((
            race::RACE_CIRCUIT_SETTING.to_owned(),
            circuit_id.to_string(),
        ));
        let scene_id = match requested_scene {
            0 => u64::from(
                crate::arena_messages::private_match_scene(race::RACE_CUSTOM_MATCH_TYPE)
                    .unwrap_or(0),
            ),
            scene => scene,
        };
        if scene_id == 0 {
            return Ok(race_failure(4849));
        }
        let Some(lobby) = self.lobby.as_ref() else {
            return Err(IdentityError::WrongPhase);
        };
        lobby
            .leave_watcher(game.player)
            .map_err(IdentityError::Store)?;
        lobby
            .leave_room(game.player)
            .map_err(IdentityError::Store)?;
        let room = lobby
            .create_custom_room(
                game.player,
                race::RACE_CUSTOM_MATCH_TYPE,
                max_player_num,
                scene_id,
                &room_settings,
                &ban_type_ids,
            )
            .map_err(IdentityError::Store)?;
        lobby
            .enter_room(game.player, &game.ticket, room.id)
            .map_err(IdentityError::Store)?;
        let Some(state) = self.room_state_info(room.id)? else {
            return Err(IdentityError::WrongPhase);
        };
        let mut output = vec![encoded_response(
            crate::capture_spectator::encode_join_room_success(&state)
                .map_err(|_| IdentityError::Protocol)?,
        )];
        if let Some(admin_data) = self.admin_level_body(game.player)? {
            output.push(encoded_response(admin_data));
        }
        output.extend(self.broadcast_room_state(
            room.id,
            crate::capture_spectator::ROOM_SYNC_ON_JOIN,
            Some(game.ticket),
        )?);
        Ok(output)
    }

    /// Game4842 `s_room_switch_settings`. Only the owner of an existing 1004
    /// room may replace its public settings. Password entries are preserved by
    /// the store and the selected-circuit key cannot be changed here.
    pub(super) fn game_race_room_switch_settings(
        &mut self,
        game: &GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        let mut input = Reader::new(payload);
        let mut room_settings = read_room_settings(&mut input)?;
        input.finish()?;
        let Some(lobby) = self.lobby.as_ref() else {
            return Err(IdentityError::WrongPhase);
        };
        let Some(room_id) = lobby
            .member_room(game.player)
            .map_err(IdentityError::Store)?
        else {
            return Ok(race_failure(4842));
        };
        let Some(room) = lobby.custom_room(room_id).map_err(IdentityError::Store)? else {
            return Ok(race_failure(4842));
        };
        if room.match_type != race::RACE_CUSTOM_MATCH_TYPE {
            return Ok(race_failure(4842));
        }
        let Some(snapshot) = lobby.snapshot(room_id).map_err(IdentityError::Store)? else {
            return Ok(race_failure(4842));
        };
        if snapshot.owner != game.player.get() as u64 {
            return Ok(race_failure(4842));
        }
        room_settings.retain(|(key, _)| key != race::RACE_CIRCUIT_SETTING);
        if race::normalize_room_settings(room.match_type, &mut room_settings).is_err()
            || !lobby
                .replace_custom_room_settings(
                    room_id,
                    game.player,
                    room.match_type,
                    &room_settings,
                )
                .map_err(IdentityError::Store)?
        {
            return Ok(race_failure(4842));
        }
        self.broadcast_room_state(
            room_id,
            crate::capture_spectator::ROOM_SYNC_ON_UPDATE,
            Some(game.ticket),
        )
    }

    /// Called after the room settings and party record are durable, but before
    /// the race state machine starts its countdown.
    pub(super) fn configure_race_mode(
        &mut self,
        room_id: crate::arena::RoomId,
    ) -> Result<(), IdentityError> {
        let (match_type, lobby_room_id) = {
            let room = self.rooms.get(room_id).ok_or(IdentityError::WrongPhase)?;
            (room.match_type(), room.lobby_room_id())
        };
        if !(1001..=1004).contains(&match_type) {
            return Ok(());
        }
        let settings = if let Some(room_id) = lobby_room_id {
            self.lobby.as_ref().ok_or(IdentityError::WrongPhase)?
                .snapshot(room_id).map_err(IdentityError::Store)?
                .ok_or(IdentityError::WrongPhase)?.room_settings
        } else {
            Vec::new()
        };
        let circuit = if match_type == race::RACE_CUSTOM_MATCH_TYPE {
            match stored_circuit_id(&settings) {
                Some(circuit_id) if circuit_id > 0 => Some(
                    self.load_party_record(circuit_id)?.ok_or(IdentityError::Protocol)?
                ),
                _ => None,
            }
        } else {
            None
        };
        let setup = race::RaceSetup::from_room_settings(match_type, &settings, circuit)
            .map_err(|_| IdentityError::Protocol)?;
        if let Some(mode) = self.mode_matches.get_mut(&room_id) {
            mode.configure_race(setup);
        }
        Ok(())
    }
}
