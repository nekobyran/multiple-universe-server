use super::*;
use crate::arena_infinite::{ArenaFrame, DamageSource};

impl RoomBotRuntime {
    pub(super) fn is_creative_target(&self, guid: u64) -> bool {
        self.creative_targets && self.states.get(&guid).is_some_and(|state| {
            state.policy.stationary && matches!(state.entry.type_id, 54000..=54003)
        })
    }

    // Native multiplayer creation records show 25 replacements in 10.009–10.121 s.
    pub(super) fn target_delay(&self, guid: u64) -> Duration {
        if self.is_creative_target(guid) {
            Duration::from_secs(10)
        } else {
            Duration::from_secs_f32(PRACTICE_TARGET_REVIVE_SECONDS)
        }
    }

    pub(crate) fn record_target_death(&mut self, guid: u64, source: DamageSource) -> Vec<ArenaFrame> {
        let retire = self.is_creative_target(guid) && !self.target_revive_at.contains_key(&guid);
        self.mark_dead_from(guid, Instant::now(), source);
        if !retire {
            return Vec::new();
        }
        [
            crate::arena_infinite::encode_tank_die(guid, source),
            crate::arena_messages::delete_entity(guid),
        ]
        .into_iter()
        .map(|body| ArenaFrame { to: None, body })
        .collect()
    }

    pub(crate) fn replace_due_targets(
        &mut self,
        now: Instant,
        catalog: &CombatCatalog,
    ) -> Result<Vec<(u64, Vec<Vec<u8>>)>, BotRuntimeError> {
        let due = self.target_revive_at.iter()
            .filter_map(|(&guid, &(at, _))| {
                (at <= now && self.is_creative_target(guid)).then_some(guid)
            })
            .collect::<Vec<_>>();
        let mut replaced = Vec::new();
        for old in due {
            let state = &self.states[&old];
            let policy = state.policy.clone();
            let slot = policy.slots.iter()
                .find(|slot| slot.entry.type_id == state.entry.type_id)
                .ok_or(BotRuntimeError::InvalidPracticeTarget)?;
            // Rebuild from the untouched scene preset. Both the entity and
            // every module get fresh IDs before the old slot is released.
            let (new, mut frames) =
                self.add_bot_at_slot(Some(slot), &slot.plan, catalog, &policy, 0, false)?;
            self.remove(old);
            frames.extend(self.initial_physics_frames_for(&[new]));
            replaced.push((old, frames));
        }
        Ok(replaced)
    }
}
