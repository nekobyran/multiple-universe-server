//! Owner cast completion is independent of cooldown recovery and buff expiry.
use super::{SkillConfig, SkillState};
use std::time::{Duration, Instant};

/// Catalog timings are decimal milliseconds. Converting a binary f32 such
/// as 0.8 directly to Duration would reject a shot exactly 800 ms later.
pub(super) fn skill_duration(seconds: f32) -> Duration {
    Duration::from_millis((seconds * 1000.0).round() as u64)
}

#[derive(Clone, Copy)]
pub(super) struct Phase {
    pub(super) ends_at: Instant,
    pub(super) cooldown: Duration,
}

impl Phase {
    pub(super) fn from_cast(config: &SkillConfig, now: Instant) -> Option<Self> {
        // 500.1 and 800.1 are the open-ended persist values used by held
        // weapons. Only a bounded cast has a predictable delayed-CD edge.
        let persist = config
            .persist_time
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0 && *seconds < 500.0)?;
        let cast = skill_duration(persist);
        let cooldown = skill_duration(config.release_cooldown()?);
        Some(Self {
            ends_at: now.checked_add(cast)?,
            cooldown,
        })
    }

    pub(super) fn ready_at(self) -> Option<Instant> {
        self.ends_at.checked_add(self.cooldown)
    }
}

impl SkillState {
    /// A discrete shot also emits Game366, but does not leave a held skill.
    pub(crate) fn active_on_detach(&self, now: Instant) -> bool {
        self.is_active_jet() || self.has_active_ray() || self.is_consuming_fuel()
            || self.timed_skill_finish_at.is_some_and(|end| end > now)
    }

    pub(super) fn schedule_cast_finish(&mut self, now: Instant, mortar: bool, skill: u32) {
        // Only the equipped module families use this path. Core 1011 and
        // other special casts have their own room-level completion handlers.
        // Removing the guided object alone does not release the owner's camera.
        let timed_module = matches!(skill,
            1051 | 1052 | 1071 | 4060 | 4061 | 4004062 | 11030 | 11031 | 4011032 |
            11040 | 11041 | 4011042 | 1204050 | 1204060 | 2013010 | 2013020 |
            3111040 | 3111041 | 3211040..=3211042 | 3604020
        );
        if !mortar && !timed_module {
            return;
        }
        if let Some(seconds) = self.config.persist_time {
            self.start_timed_skill_phase(now + skill_duration(seconds));
        }
    }

    pub(crate) fn start_timed_skill_phase(&mut self, finish_at: Instant) {
        self.timed_skill_finish_at = Some(finish_at);
    }

    pub(crate) fn broadcast_phase_stop(&self) -> bool {
        self.config.component() == Some("skill_mortar")
            || matches!(self.config.type_id, Some(
                1071 | 1204050 | 1204060 | 2013010 | 2013020 | 3111040 | 3111041 |
                3211040..=3211042 | 3604020
            ))
    }

    pub(crate) fn take_timed_skill_finish(&mut self, now: Instant) -> bool {
        if self.timed_skill_finish_at.is_some_and(|finish_at| now >= finish_at) {
            self.timed_skill_finish_at = None;
            return true;
        }
        false
    }

    /// A late room tick must not restart the cooldown or suppress Game352.
    pub(crate) fn timed_release_cooldown(&self, now: Instant) -> Option<f32> {
        let cd = self.config.release_cooldown()?;
        let left = self.ready_at.saturating_duration_since(now).as_secs_f32();
        (left > 0.0).then_some(left.min(cd))
    }

    pub(super) fn idle_timed_release(&self, now: Instant) -> bool {
        self.config.delay_cd != 0
            && (matches!(self.config.component(), Some("skill_emp" | "skill_camouflage"))
                || matches!(self.config.type_id, Some(1051 | 1052)))
            && self.timed_skill_finish_at.is_none_or(|end| now >= end)
    }
}
