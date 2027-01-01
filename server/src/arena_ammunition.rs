//! Per-block ammunition clock used by casts and direct placement.
use super::{CombatCatalog, EquipmentControl, SkillConfig};
use crate::arena::ArenaMember;
use crate::arena_messages;
use std::time::{Duration, Instant};

const RECOVERY_DELAY: Duration = Duration::from_secs(1);
const TICK_MS: u64 = 40;

#[derive(Clone)]
pub(super) struct AmmunitionState {
    // All recovered intervals are integral milliseconds, including 430 and
    // 600. Store progress rather than repeatedly rounding fractional rounds.
    round_ms: u64,
    capacity_ms: u64,
    charge_ms: u64,
    pub(super) recovery_cursor: Instant,
}

impl AmmunitionState {
    pub(super) fn new(skill: &SkillConfig, now: Instant) -> Option<Self> {
        let capacity = u8::try_from(skill.ammunition_amount?).ok()?;
        let interval = skill.ammunition_inc_interval?;
        let round_ms = (interval * 1000.0).round() as u64;
        if capacity == 0 || !interval.is_finite() || round_ms == 0 {
            return None;
        }
        let capacity_ms = round_ms * u64::from(capacity);
        Some(Self {
            round_ms,
            capacity_ms,
            charge_ms: capacity_ms,
            recovery_cursor: now,
        })
    }

    pub(super) fn rounds(&self) -> u8 {
        (self.charge_ms / self.round_ms) as u8
    }

    pub(super) fn consume(&mut self, now: Instant) {
        self.charge_ms -= self.round_ms;
        self.recovery_cursor = now + RECOVERY_DELAY;
    }

    /// The native skill arms a one-second timer on consumption and then a
    /// repeating 40 ms timer. Room updates (30 Hz) do not align with it.
    pub(super) fn advance(&mut self, now: Instant) {
        if self.charge_ms == self.capacity_ms {
            return;
        }
        let elapsed_ms = now.saturating_duration_since(self.recovery_cursor).as_millis() as u64;
        let earned_ms = elapsed_ms / TICK_MS * TICK_MS;
        self.recovery_cursor += Duration::from_millis(earned_ms);
        self.charge_ms = (self.charge_ms + earned_ms).min(self.capacity_ms);
    }
}

impl ArenaMember {
    /// Game1000 rebuilds the local skill components. Only the owner receives
    /// these counters. Account for elapsed reload time once, just as a room
    /// tick would, without starting a cast or resetting any deadline.
    pub(crate) fn owner_skill_snapshot(&mut self, catalog: &CombatCatalog, now: Instant) -> Vec<Vec<u8>> {
        let garage = crate::blueprints::garage_mode(self.plan.id);
        let mut frames = Vec::new();
        for block in &self.plan.plan {
            let Ok(grid) = <[i16; 3]>::try_from(block.position.as_slice()) else { continue };
            if !self.health.get(&super::grid_position_key(grid))
                .is_some_and(|hp| hp.block_guid == block.id && hp.hp > 0)
            {
                continue;
            }
            if let Some(state) = self.skills.get_mut(&block.id) {
                frames.extend(state.fuel_message(block.id));
                if let Some(ammo) = &mut state.ammunition {
                    // A repair may finish on the same tick as a reload.
                    // Commit the displayed count so the tick cannot repeat it.
                    ammo.advance(now);
                    frames.push(arena_messages::skill_ammunition(1048, block.id, ammo.rounds()));
                }
                // A fire interval is not a Game1044 cooldown. A bounded
                // delayed cast reserves the whole active phase in ready_at.
                let left = state.ready_at.saturating_duration_since(now);
                if !left.is_zero() && let Some(cd) = state.config.cd
                    && left <= super::cast_phase::skill_duration(cd)
                    && (state.config.delay_cd == 0
                        || state.release_cd_from.is_some_and(|start| now >= start))
                {
                    frames.push(arena_messages::skill_cd_start(block.id, left.as_secs_f32()));
                }
                continue;
            }
            // Unused physical blocks have no SkillState yet. Resolve the
            // actual mode row, including builder and race jet aliases.
            let Some(config) = catalog.weapon_type_id(garage, block.block_type, EquipmentControl::Player)
                .and_then(|id| catalog.skills.get(&id)) else { continue };
            if let Some(fuel) = config.fuel() {
                frames.push(crate::bot_ai::encode_skill_fuel_update_365(block.id, fuel.amount, 0, 1.0));
            }
            if let Some(ammo) = AmmunitionState::new(config, now) {
                frames.push(arena_messages::skill_ammunition(1048, block.id, ammo.rounds()));
            }
        }
        frames
    }
}
