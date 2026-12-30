//! Per-block ammunition clock used by casts and direct placement.
use super::SkillConfig;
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
