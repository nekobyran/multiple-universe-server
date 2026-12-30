//! The physical laser block, its skill ID and the sustained ray may differ.

use super::{BlockFightData, CombatCatalog, SkillConfig, WeaponDamage, is_hand_gun_skill};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const PLAYER_LASER: u32 = 4_004_142;
const SHARED_RAY: u32 = 4141;
const CIRCUIT_BLOCK: u32 = 3_404_142;
const CIRCUIT_LASER: u32 = 4144;

/// A Game1038 pulse can be reported after the player moves the barrel or
/// releases the trigger. Keep the pose that was sent with that pulse.
#[derive(Clone, Copy)]
pub(crate) struct HeldRayPulse {
    pub session: u32,
    pub skill: u32,
    pub damage_id: u32,
    pub range: f32,
    pub origin: [f32; 3],
    pub direction: [f32; 3],
    pub fired: Instant,
}

impl HeldRayPulse {
    pub(crate) fn accepts(self, skill: u32, action: &str) -> bool {
        self.skill == skill && action == format!("damage_{}", self.damage_id)
    }

    pub(crate) fn hit_distance(
        self,
        room: &crate::arena::ArenaRoom,
        attacker: u64,
        target: u64,
        hash: u32,
    ) -> Option<f32> {
        let (distance, first) = super::first_tank_block_on_ray(
            room, attacker, self.origin, self.direction, self.range,
        )?;
        if first.target != target || first.block_hash != hash {
            return None;
        }
        let blocked = room.geometry.as_deref().is_some_and(|scene| {
            matches!(scene.raycast(self.origin, self.direction, distance),
                crate::arena_geometry::RaySample::Hit { distance: wall, .. }
                    if wall + 0.05 < distance)
        });
        (!blocked).then_some(distance)
    }

    pub(crate) fn distant_core(self, distance: f32, block: Option<u32>) -> bool {
        // Captured 4140 core hits cost 60 at up to 328 and 36 from 1066.
        // 1050 is a private first-face cutoff, not a recovered table field.
        self.skill == 4140 && self.damage_id == 4140 && distance >= 1050.0
            && block.is_some_and(super::is_core)
    }
}

impl crate::arena::ArenaRoom {
    pub(crate) fn settle_distant_laser_core(
        &mut self,
        ticket: Option<crate::arena::MemberId>,
        target: u64,
        hash: u32,
        attacker: u64,
        origin: [f32; 3],
        break_core: bool,
        catalog: &CombatCatalog,
    ) -> Option<crate::arena::HitOutcome> {
        // Supply the final route so ordinary core lookup cannot restore 60.
        let damage = 36;
        let route = Some(crate::combat_damage::DamageRoute::Hull { damage, versus_core: true });
        match ticket {
            Some(id) => self.settle_member_hit_routed(
                id, hash, damage, b"damage_4140", attacker, origin, break_core, catalog, route,
            ),
            None => self.settle_bot_hit_routed(
                attacker, target, hash, damage, b"damage_4140", break_core, catalog, route,
            ),
        }
    }
}

/// Private allowance for the round trip and delayed final hits. Retain
/// spent IDs too, so neither a second report nor a second target can reuse one.
const REPORT_AGE: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
pub(crate) struct HeldRayPulses {
    records: VecDeque<(HeldRayPulse, bool)>,
    last_receipt: Option<Instant>,
}

impl HeldRayPulses {
    pub(crate) fn emit(&mut self, pulse: HeldRayPulse) {
        while self.records.front().is_some_and(|(old, _)| {
            pulse.fired.saturating_duration_since(old.fired) > REPORT_AGE
        }) {
            self.records.pop_front();
        }
        self.records.push_back((pulse, false));
    }

    pub(crate) fn issued(&self) -> bool {
        !self.records.is_empty()
    }

    pub(crate) fn pending(&self, session: u32, now: Instant) -> Option<HeldRayPulse> {
        self.records.iter().rev().find_map(|(pulse, spent)| {
            (!spent && pulse.session == session
                && now.saturating_duration_since(pulse.fired) <= REPORT_AGE).then_some(*pulse)
        })
    }

    pub(crate) fn settle(&mut self, session: u32, now: Instant) {
        if let Some((_, spent)) = self.records.iter_mut().find(|(p, _)| p.session == session) {
            *spent = true;
            self.last_receipt = Some(now);
        }
    }

    pub(crate) fn was_pulse_receipt(&self, time: Instant) -> bool {
        self.last_receipt == Some(time)
    }
}

impl SkillConfig {
    /// The original hand gun ticks separately from the cooldown on release.
    pub(crate) fn hand_gun_interval(&self) -> Option<f32> {
        is_hand_gun_skill(self)
            .then(|| self.fire_cadence().unwrap_or(super::HAND_GUN_SHOT_INTERVAL))
    }
}

/// Both archived catalogs give the same skill row as 4141 except for its
/// type_id. The reference held-ray handler also binds 4004142 to the 4141
/// ray. The AI's persist_4142 and persist_5004141 are separate actions.
pub(super) fn shared_ray(skill: &SkillConfig) -> Option<u32> {
    (skill.type_id == Some(PLAYER_LASER)
        && is_hand_gun_skill(skill)
        && CombatCatalog::start_action_ids(skill) == ["persist_4141"])
        .then_some(SHARED_RAY)
}

/// Use the measured ray profile, not a new claim of measured tier-three HP.
/// Keep the installed skill ID so ammunition, gun identity and timing stay local.
pub(super) fn bind_player_profiles(
    skills: &mut BTreeMap<u32, SkillConfig>,
    damage: &mut BTreeMap<u32, WeaponDamage>,
    base: &BTreeMap<u32, BlockFightData>,
    circuit: Option<&BTreeMap<u32, BlockFightData>>,
) {
    if let Some(skill) = skills.get_mut(&PLAYER_LASER)
        && let Some(ray) = shared_ray(skill)
        && let Some(profile) = damage.get(&ray).copied()
    {
        let effective = damage.entry(PLAYER_LASER).or_insert(profile);
        skill.damage = Some(effective.damage_vs_module);
    }

    // The ordinary 4140 -> 4143 circuit override already inherits the
    // physical block's profile in the catalog loader. Apply that same private
    // rule to 3404142 only after binding its player ray. Do not substitute
    // the emitter: circuit still has its own 4144 action and no fuel meter.
    if base.get(&CIRCUIT_BLOCK).and_then(|row| row.weapon_id) == Some(PLAYER_LASER)
        && circuit.and_then(|rows| rows.get(&CIRCUIT_BLOCK))
            .and_then(|row| row.weapon_id) == Some(CIRCUIT_LASER)
        && let Some(profile) = damage.get(&PLAYER_LASER).copied()
        && let Some(skill) = skills.get_mut(&CIRCUIT_LASER)
    {
        let effective = damage.entry(CIRCUIT_LASER).or_insert(profile);
        skill.damage = Some(effective.damage_vs_module);
    }
}
