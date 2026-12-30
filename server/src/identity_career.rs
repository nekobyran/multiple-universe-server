use super::{ClearFrame, IdentityCore, IdentityError, PlayerId, Reader, fields, response, wire};
use crate::players::career::CareerRound;

const KEYS: [&str; 5] = [
    "game_num", "game_time", "kill_num", "death_num", "max_series_kill_num"
];

impl IdentityCore {
    pub(super) fn record_arena_rounds(
        &self, room_id: u64, frames: &[crate::arena_infinite::ArenaFrame], now: f64,
    ) -> Result<(), IdentityError> {
        let Some(room) = self.rooms.get(room_id) else { return Ok(()) };
        let Some(rules) = room.infinite.as_ref() else { return Ok(()) };
        for frame in frames {
            let Some(guid) = frame.to else { continue };
            if !matches!(wire::decode_message_id(&frame.body), Some((562, _))) {
                continue;
            }
            let Some(member) = room.members.values().find(|m| m.player.id.get() as u64 == guid)
                else { continue };
            let Some(score) = rules.competitor(guid) else { continue };
            self.store.record_round(member.player.id, self.world.season_id(), CareerRound {
                room: room_id,
                start_ms: (rules.start_time() * 1000.0).round() as i64,
                mode: room.match_type,
                seconds: rules.battle_seconds(now),
                kills: score.kills,
                deaths: score.deaths,
                streak: score.max_streak,
            }).map_err(IdentityError::Store)?;
        }
        Ok(())
    }

    pub(super) fn career_reply(&self, player: PlayerId, id: u16, payload: &[u8])
        -> Result<Vec<ClearFrame>, IdentityError>
    {
        let mut input = Reader::new(payload);
        if id == 1704 {
            let guid = input.u64()?;
            let _season = input.u32()?;
            let count = input.count()?;
            if input.remaining().len() != count * 4 {
                return Err(IdentityError::Protocol);
            }
            // Private rooms have no global leaderboard. No ranks are assigned.
            let mut body = fields::encode_u64(guid);
            body.extend([0, 0]);
            return Ok(vec![response(672, body)?]);
        }
        let season = input.u32()?;
        input.finish()?;
        let mut body = fields::encode_u64(player.get() as u64);
        if id == 4862 {
            body.extend(fields::encode_u32(season));
            body.extend([0, 0]); // No tier or master score until ranked play is supported.
            return Ok(vec![response(1504, body)?]);
        }
        let rows = self.store.career(player, season).map_err(IdentityError::Store)?;
        body.extend(fields::encode_uleb32(rows.len()));
        for (mode, scores) in rows {
            body.extend(fields::encode_u64(mode));
            body.extend(fields::encode_uleb32(KEYS.len()));
            for (key, value) in KEYS.into_iter().zip(scores) {
                body.extend(fields::encode_string(key.as_bytes()).map_err(|_| IdentityError::Protocol)?);
                body.extend(fields::encode_f64(value));
            }
        }
        body.extend(fields::encode_u32(season));
        body.extend(fields::encode_u32(0)); // Unranked region
        Ok(vec![response(1321, body)?])
    }
}
