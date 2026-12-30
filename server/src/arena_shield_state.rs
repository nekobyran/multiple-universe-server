//! Current shield switches, damaged parts and server-selected generator hits.
use super::{ArenaMember, ArenaRoom, HitOutcome, MemberId, combat};
use crate::arena_messages;
use crate::combat_shield::{ShieldSync, ordinary_shield_capacity};

impl ArenaMember {
    fn shield_at(&self, hash: u32, block: &combat::BlockHealth) -> Option<ShieldSync> {
        let state = self.skills.get(&block.block_guid);
        if combat::is_ult_shield_block(block.block_type) {
            return Some(state.map_or(ShieldSync {
                enabled: false, destroyed: false, status: Some(0.0), low_energy: None,
            }, combat::SkillState::shield_sync));
        }
        ordinary_shield_capacity(block.block_type)?;
        Some(self.shields.get(hash).map_or_else(|| ShieldSync {
            enabled: state.is_none_or(|s| s.shield_sync().enabled),
            destroyed: false, status: Some(1.0), low_energy: None,
        }, |pool| pool.sync()))
    }

    /// Game1000 recreates blocks at full health. Only damaged survivors
    /// need HP corrections. Shields also need a switch and pool snapshot.
    pub(crate) fn combat_snapshot(&self, include_hp: bool) -> Vec<Vec<u8>> {
        let guid = self.player.id.get() as u64;
        let mut frames = Vec::new();
        for (&hash, block) in &self.health {
            if include_hp && block.hp < block.max_hp {
                frames.push(arena_messages::combat_hp(guid, hash, block.hp));
                frames.push(arena_messages::combat_hp_status(
                    guid, hash, combat::hp_status(block.hp, block.max_hp),
                ));
            }
            if let Some(sync) = self.shield_at(hash, block) {
                frames.push(arena_messages::combat_sync_shield(
                    guid, hash, sync.enabled, sync.status.unwrap_or(0.0),
                ));
            }
        }
        frames
    }
}

impl ArenaRoom {
    /// Use the same switch and remaining energy for physical projectiles,
    /// their impact effects and the direct hitscan path.
    pub(crate) fn generator_exposed(&self, target: u64, block_hash: u32, kind: u32) -> bool {
        (combat::is_ult_shield_block(kind) || ordinary_shield_capacity(kind).is_some())
            && !self.piercer_intercepted(combat::hitscan::HitTarget { target, block_hash }, false)
    }

    /// Only for contacts selected by the server or verified against the first
    /// occupied cell. Game3023 and unverified shield reports stay pool-only.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_physical_hit(
        &mut self,
        ticket: Option<MemberId>,
        target: combat::hitscan::HitTarget,
        damage: u16,
        action: &[u8],
        attacker: u64,
        origin: [f32; 3],
        break_core: bool,
        catalog: &combat::CombatCatalog,
    ) -> Option<HitOutcome> {
        let kind = self.block_type_of(target.target, target.block_hash)?;
        if self.generator_exposed(target.target, target.block_hash, kind) {
            let amount = catalog.action_damage(action)
                .map_or(damage, |row| row.damage_vs_module);
            return self.hit_generator_hull(ticket, target, amount, action, attacker, origin, catalog);
        }
        match ticket {
            Some(ticket) => self.resolve_member_hit(
                ticket, target.block_hash, damage, action, attacker, origin, break_core, catalog,
            ),
            None => self.resolve_bot_hit_from(
                attacker, target.target, target.block_hash, damage, action, break_core, catalog,
            ),
        }
    }

    /// An emitter that struck an exposed generator runs the hull action,
    /// not the barrier action. A radial hit has already paid its falloff.
    pub(super) fn projectile_generator_hit(
        &mut self,
        ticket: Option<MemberId>,
        target: combat::hitscan::HitTarget,
        shell: &super::volley::BotShellHit,
        action: &str,
        break_core: bool,
        catalog: &combat::CombatCatalog,
    ) -> Option<HitOutcome> {
        let owner = shell.intent.tank_guid;
        let action = if shell.area { catalog.grenade_radial_action(action) } else { action };
        let hit = self.hit_generator_hull(
            ticket, target, shell.damage, action.as_bytes(), owner, shell.position, catalog,
        )?;
        if !shell.area && let Some(blast) = catalog.grenade_blast(action.as_bytes()) {
            self.queue_grenade_splash(
                owner, target.target, target.block_hash, shell.damage, action.as_bytes(),
                shell.position, break_core, blast, catalog,
            );
        }
        Some(hit)
    }

    /// A ray can hit the physical generator of a closed barrier. An overlap
    /// inside the hull can damage an adjacent 7020 even with a full pool.
    pub(crate) fn piercer_intercepted(
        &self,
        target: combat::hitscan::HitTarget,
        secondary: bool,
    ) -> bool {
        if let Some(member) = self.members.values().find(|m| m.player.id.get() as u64 == target.target) {
            let Some(block) = member.health.get(&target.block_hash) else { return false };
            if secondary && !combat::is_ult_shield_block(block.block_type) {
                return false;
            }
            return member.shield_at(target.block_hash, block).is_some_and(|sync| sync.enabled);
        }
        !secondary && self.bots.health(target.target)
            .and_then(|health| health.get(&target.block_hash))
            .is_some_and(|block| ordinary_shield_capacity(block.block_type).is_some())
            && self.bots.ordinary_shield_active(target.target, target.block_hash).unwrap_or(true)
    }

    /// Only for physical generators selected by server collision checks.
    /// Explicit client shield reports never use this route.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hit_generator_hull(
        &mut self,
        ticket: Option<MemberId>,
        target: combat::hitscan::HitTarget,
        damage: u16,
        action: &[u8],
        attacker: u64,
        origin: [f32; 3],
        catalog: &combat::CombatCatalog,
    ) -> Option<HitOutcome> {
        let hull = Some(crate::combat_damage::DamageRoute::Hull { damage, versus_core: false });
        match ticket {
            Some(id) => self.settle_member_hit_routed(
                id, target.block_hash, damage, action, attacker, origin, false, catalog, hull,
            ),
            None => self.settle_bot_hit_routed(
                attacker, target.target, target.block_hash, damage, action, false, catalog, hull,
            ),
        }
    }
}
