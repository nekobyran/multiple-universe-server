use super::{PlayerId, PlayerStore, PlayerStoreError};
use rusqlite::params;

pub(crate) struct CareerRound {
    pub room: u64,
    pub start_ms: i64,
    pub mode: u16,
    pub seconds: f64,
    pub kills: u32,
    pub deaths: u32,
    pub streak: u32,
}

impl PlayerStore {
    pub(crate) fn record_round(&self, player: PlayerId, season: u32, round: CareerRound)
        -> Result<(), PlayerStoreError>
    {
        self.connection.execute(
            "INSERT INTO player_career_rounds
             (player_id,season,room,start_ms,mode,seconds,kills,deaths,streak)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(player_id,season,room,start_ms) DO NOTHING",
            params![player.get(), season, round.room as i64, round.start_ms,
                    round.mode, round.seconds, round.kills, round.deaths, round.streak],
        ).map_err(PlayerStoreError::Storage)?;
        Ok(())
    }

    pub(crate) fn career(&self, player: PlayerId, season: u32)
        -> Result<Vec<(u64, [f64; 5])>, PlayerStoreError>
    {
        let mut query = self.connection.prepare(
            "SELECT mode,count(*),sum(seconds),sum(kills),sum(deaths),max(streak)
             FROM player_career_rounds WHERE player_id=?1 AND (season=?2 OR ?2=0)
             GROUP BY mode ORDER BY mode"
        ).map_err(PlayerStoreError::Storage)?;
        let rows = query.query_map(params![player.get(), season], |r| {
            Ok((u64::from(r.get::<_, u16>(0)?), [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?]))
        }).map_err(PlayerStoreError::Storage)?;
        rows.collect::<Result<_, _>>().map_err(PlayerStoreError::Storage)
    }
}
