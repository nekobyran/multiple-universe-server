//! One ordered garage selection per editor party and team.
use super::{PlayerStore, PlayerStoreError, params};

impl PlayerStore {
    pub(crate) fn party_selections(&self, party: u64) -> Result<String, PlayerStoreError> {
        self.connection.query_row(
            "SELECT json_group_object(CAST(team_id AS TEXT), json(blueprint_ids))
             FROM (SELECT team_id, blueprint_ids FROM party_team_selections
                   WHERE party_id = ?1 ORDER BY team_id)",
            [i64::try_from(party).map_err(|_| PlayerStoreError::InvalidPartyEditor)?],
            |row| row.get(0),
        ).map_err(PlayerStoreError::from)
    }

    pub(crate) fn set_party_selection(
        &self,
        party: u64,
        team: u32,
        ids: &[u32],
    ) -> Result<String, PlayerStoreError> {
        let list = serde_json::to_string(ids).map_err(|_| PlayerStoreError::InvalidPartyEditor)?;
        let tx = self.connection.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO party_team_selections (party_id, team_id, blueprint_ids)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(party_id, team_id) DO UPDATE SET blueprint_ids = excluded.blueprint_ids",
            params![i64::try_from(party).map_err(|_| PlayerStoreError::InvalidPartyEditor)?, team, list],
        )?;
        let selections = self.party_selections(party)?;
        tx.commit()?;
        Ok(selections)
    }
}
