//! Non-switch ultimate energy owned by one live room member.
//!
//! The 402 preview and pk_battle variant use their own recovered rows.
//! Reset after an accepted non-switch cast is private compatibility policy.
//! A vehicle copy keeps the existing copy ledger as its sole energy source.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use crate::arena::combat::{CombatCatalog, EquipmentControl, bomb_plane_flight};
use crate::arena::{ArenaRoom, MemberId, Participation};
use crate::arena_cluster_tracker::{SHOWROOM_TYPE, VARIANT_SKILL, WEAPON_TYPE};
use crate::arena_copy_tank::CopyEnergy;
use crate::arena_infinite::ArenaFrame;
use crate::{fields, wire};

const MAX_ENERGY: f32 = 100.0;
const SHOWROOM_PER_SECOND: f32 = 50.0;
const PK_PER_SECOND: f32 = 0.16;
const PK_PER_DAMAGE: f32 = 0.0005;

#[derive(Clone, Copy, PartialEq)]
struct Rates {
    second: f32,
    damage: f32,
    kill: f32,
}

// info_ult_skill rows, indexed by the actual single_train skill, not the
// similarly named preview variants. Each requires a full 100 units.
fn training_rates(kind: u32) -> Option<Rates> {
    let (second, damage, kill) = match kind {
        1204050 => (5.0, 0.002, 20.0),
        1204060 => (0.5, 0.002, 20.0),
        1204070 => (5.0, 0.002, 40.0),
        2013010 => (0.6, 0.002, 8.6),
        2013020 => (0.54, 0.0018, 7.74),
        2013030 => (0.8, 0.002, 17.2),
        3104020 => (0.8, 0.002, 17.2),
        3111040 => (0.78, 0.0026, 11.18),
        3111041 => (50.0, 0.002, 8.6),
        _ => return None,
    };
    Some(Rates { second, damage, kill })
}

pub(crate) fn training_ultimate(mode: u16, kind: u32) -> bool {
    mode == 400 && training_rates(kind).is_some()
}

struct Entry {
    owner: u64,
    blocks: Vec<u64>,
    rates: Rates,
    energy: CopyEnergy,
}

#[derive(Default)]
pub(crate) struct RoomShowroomEnergy {
    entries: BTreeMap<MemberId, Entry>,
}

pub(crate) fn energy_frame(owner: u64, amount: f32) -> Vec<u8> {
    let mut body = wire::encode_message_id(368).expect("native Game368");
    body.extend(fields::encode_u64(owner));
    body.extend(fields::encode_f32(amount));
    body
}

fn live_equipment(
    room: &ArenaRoom,
    catalog: &CombatCatalog,
    ticket: MemberId,
) -> Option<(u64, Vec<u64>, Rates)> {
    if !room.accepting_entrants
        || (matches!(room.match_type(), 1200..=1202) && room.copy_tanks.is_active(ticket))
    {
        return None;
    }
    let member = room.members.get(&ticket)?;
    let (physical, skill, rate) = match room.match_type() {
        400 => {
            let mut equipped = member.plan.plan.iter().filter_map(|block| {
                training_rates(block.block_type).map(|rates| (block.block_type, rates))
            });
            let (kind, rates) = equipped.next()?;
            // Multiple copies share one meter. Never combine distinct skills.
            if equipped.any(|(other, _)| other != kind) {
                return None;
            }
            (kind, kind, rates)
        }
        402 => (SHOWROOM_TYPE, SHOWROOM_TYPE, Rates {
            second: SHOWROOM_PER_SECOND, damage: 0.0, kill: 0.0,
        }),
        1200..=1202 => (WEAPON_TYPE, VARIANT_SKILL, Rates {
            second: PK_PER_SECOND, damage: PK_PER_DAMAGE, kill: 0.0,
        }),
        _ => return None,
    };
    let owner = member.player.id.get() as u64;
    if !member.entered
        || member.dismantled
        || member.participation != Participation::Combat
        || !bomb_plane_flight::alive(room, owner)
    {
        return None;
    }
    let garage = crate::blueprints::garage_mode(member.plan.id);
    let blocks: Vec<_> = member
        .plan
        .plan
        .iter()
        .filter(|block| {
            block.block_type == physical
                && member.health.values().any(|health| {
                    health.block_guid == block.id && health.hp > 0
                })
                && catalog
                    .weapon(garage, block, EquipmentControl::Player)
                    .is_some_and(|weapon| weapon.weapon_type_id == skill)
        })
        .map(|block| block.id)
        .collect();
    (!blocks.is_empty()).then_some((owner, blocks, rate))
}

impl RoomShowroomEnergy {
    /// A vehicle copy changes the active equipment and uses its existing ledger.
    pub(crate) fn discard(&mut self, ticket: MemberId) {
        self.entries.remove(&ticket);
    }

    fn entry(&mut self, ticket: MemberId, owner: u64, blocks: Vec<u64>, rate: Rates, now: Instant) -> &mut Entry {
        let changed = self.entries.get(&ticket).is_none_or(|entry| {
            entry.owner != owner || entry.blocks != blocks || entry.rates != rate
        });
        if changed {
            self.entries.insert(ticket, Entry {
                owner,
                blocks,
                rates: rate,
                energy: CopyEnergy::new(now, rate.second),
            });
        }
        self.entries.get_mut(&ticket).expect("entry just established")
    }

    pub(crate) fn tick(
        &mut self,
        room: &ArenaRoom,
        catalog: &CombatCatalog,
        now: Instant,
        online: impl Fn(MemberId) -> bool,
    ) -> Vec<ArenaFrame> {
        let eligible: Vec<_> = room.members.keys().copied().filter_map(|ticket| {
            online(ticket)
                .then(|| live_equipment(room, catalog, ticket))
                .flatten()
                .map(|(owner, blocks, rate)| (ticket, owner, blocks, rate))
        }).collect();
        let active: BTreeSet<_> = eligible.iter().map(|(ticket, _, _, _)| *ticket).collect();
        self.entries.retain(|ticket, _| active.contains(ticket));
        let mut frames = Vec::new();
        for (ticket, owner, blocks, rate) in eligible {
            let changed = self.entries.get(&ticket).is_none_or(|entry| {
                entry.owner != owner || entry.blocks != blocks || entry.rates != rate
            });
            let entry = self.entry(ticket, owner, blocks, rate, now);
            let before = entry.energy.amount;
            entry.energy.advance(now);
            if changed || before.floor() != entry.energy.amount.floor() {
                frames.push(ArenaFrame {
                    to: Some(owner),
                    body: energy_frame(owner, entry.energy.amount),
                });
            }
        }
        frames
    }

    /// Only room-settled HP and kills count. A 402 preview has no hit credit.
    pub(crate) fn credit_settlement(
        &mut self,
        room: &ArenaRoom,
        catalog: &CombatCatalog,
        attacker: u64,
        damage: u32,
        kills: u32,
        now: Instant,
    ) -> Vec<ArenaFrame> {
        if (damage == 0 && kills == 0) || !matches!(room.match_type(), 400 | 1200..=1202) {
            return Vec::new();
        }
        let Some(ticket) = room.members.iter().find_map(|(&ticket, member)| {
            (member.player.id.get() as u64 == attacker).then_some(ticket)
        }) else {
            return Vec::new();
        };
        let Some((owner, blocks, rate)) = live_equipment(room, catalog, ticket) else {
            return Vec::new();
        };
        let credit = damage as f32 * rate.damage + kills as f32 * rate.kill;
        if credit == 0.0 {
            return Vec::new();
        }
        let entry = self.entry(ticket, owner, blocks, rate, now);
        entry.energy.advance(now);
        let before = entry.energy.amount;
        entry.energy.amount = (before + credit).min(MAX_ENERGY);
        if entry.energy.amount == before {
            return Vec::new();
        }
        vec![ArenaFrame { to: Some(owner), body: energy_frame(owner, entry.energy.amount) }]
    }

    pub(crate) fn ready_owner(&self, owner: u64) -> bool {
        self.entries.values().any(|entry| entry.owner == owner && entry.energy.amount >= MAX_ENERGY)
    }

    pub(crate) fn ready(&self, ticket: MemberId, block: u64) -> bool {
        self.entries.get(&ticket).is_some_and(|entry| entry.blocks.contains(&block) && entry.energy.ready())
    }

    /// The caller invokes this only after the same block receives Game1047.
    pub(crate) fn consume(&mut self, ticket: MemberId, block: u64) -> Option<(u64, Vec<u64>)> {
        let entry = self.entries.get_mut(&ticket)?;
        if !entry.blocks.contains(&block) || !entry.energy.ready() {
            return None;
        }
        entry.energy.amount = 0.0;
        Some((entry.owner, entry.blocks.clone()))
    }

    pub(crate) fn snapshot(&self, ticket: MemberId) -> Option<Vec<u8>> {
        let entry = self.entries.get(&ticket)?;
        Some(energy_frame(entry.owner, entry.energy.amount))
    }
}
