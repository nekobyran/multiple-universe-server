//! Room-owned pulse deadlines for one held firegun on each live vehicle.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::firegun_hit::FiregunIssue;
use crate::arena::MemberId;

// One continuous 330401000 contact refreshed at 248, 270, 262, 247, 260
// and 241 ms. These are status timestamps, not a separate damage timer.
pub(crate) const PULSE_INTERVAL: Duration = Duration::from_millis(250);
const BURN_TIME: Duration = Duration::from_secs(3);
const VEHICLE_BURN: u32 = 330_401_000;
const MODULE_BURN: u32 = 3_304_010;
// The neighboring original firegun buff lasts three seconds, but its repair
// binding is not established. This is the private server's repair rule.
pub(crate) const REPAIR_LOCK_SECONDS: f64 = 3.0;

pub(crate) fn manages(block_type: u32, weapon_type: u32) -> bool {
    matches!(block_type, 3_304_010 | 5_014_010) && is_firegun_weapon(weapon_type)
}

pub(crate) fn is_firegun_weapon(weapon_type: u32) -> bool {
    matches!(weapon_type, 3_304_010 | 3_304_011 | 5_014_011)
}

#[derive(Default)]
pub(crate) struct RoomFireguns {
    active: BTreeMap<(MemberId, u64), FiregunHold>,
    burns: BTreeMap<(u64, u64), Burn>,
}

struct Burn {
    kind: u32,
    skin: u32,
    until: Instant,
}

struct FiregunHold {
    next_pulse: Instant,
    last_issue: Option<FiregunIssue>,
}

impl RoomFireguns {
    pub(crate) fn burn(
        &mut self,
        tank: u64,
        block: u64,
        skin: u32,
        first_on_tank: bool,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        use crate::combat_status::{encode_buff_add, encode_buff_del, encode_buff_refresh};
        let mut frames = Vec::new();
        for (guid, kind) in [(tank, VEHICLE_BURN), (block, MODULE_BURN)] {
            if kind == VEHICLE_BURN && !first_on_tank {
                continue;
            }
            let key = (tank, guid);
            if let Some(previous) = self.burns.get_mut(&key) {
                if previous.until > now && previous.skin == skin {
                    previous.until = now + BURN_TIME;
                    frames.push(encode_buff_refresh(guid, kind, BURN_TIME.as_secs_f32()));
                    continue;
                }
                frames.push(encode_buff_del(guid, previous.kind, previous.skin));
            }
            frames.push(encode_buff_add(guid, kind, skin));
            self.burns.insert(key, Burn { kind, skin, until: now + BURN_TIME });
        }
        frames
    }

    pub(crate) fn clear_burns(&mut self, tank: u64) {
        self.burns.retain(|&(owner, _), _| owner != tank);
    }

    pub(crate) fn expire_burns(
        &mut self,
        now: Instant,
        mut present: impl FnMut(u64, u64) -> bool,
    ) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        self.burns.retain(|&(tank, guid), burn| {
            if now < burn.until {
                return true;
            }
            if present(tank, guid) {
                frames.push(crate::combat_status::encode_buff_del(guid, burn.kind, burn.skin));
            }
            false
        });
        frames
    }

    pub(crate) fn begin(&mut self, owner: MemberId, block: u64, now: Instant) {
        self.active.insert(
            (owner, block),
            FiregunHold {
                next_pulse: now,
                last_issue: None,
            },
        );
    }

    pub(crate) fn stop(&mut self, owner: MemberId, block: u64) -> bool {
        self.active.remove(&(owner, block)).is_some()
    }

    pub(crate) fn clear_owner(&mut self, owner: MemberId) {
        self.active.retain(|(ticket, _), _| *ticket != owner);
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = (MemberId, u64)> + '_ {
        self.active.keys().copied()
    }

    pub(crate) fn take_due(&mut self, owner: MemberId, block: u64, now: Instant) -> bool {
        let Some(hold) = self.active.get_mut(&(owner, block)) else {
            return false;
        };
        if now < hold.next_pulse {
            return false;
        }
        // Keep the phase on normal room ticks and skip any missed deadlines.
        let following = hold.next_pulse + PULSE_INTERVAL;
        hold.next_pulse = if following > now {
            following
        } else {
            now + PULSE_INTERVAL
        };
        true
    }

    pub(crate) fn new_issue(
        &mut self,
        owner: MemberId,
        block: u64,
        issue: Option<FiregunIssue>,
    ) -> Option<FiregunIssue> {
        let hold = self.active.get_mut(&(owner, block))?;
        if std::mem::replace(&mut hold.last_issue, issue) == issue {
            None
        } else {
            issue
        }
    }
}


