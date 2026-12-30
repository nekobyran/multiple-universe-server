//! Select the recovered bow action before the room validates the barrel.
//! Only the current cast changes. The catalog retains all four stages.

use super::EquippedWeapon;
use std::time::Duration;

pub(super) const BLOCK: u32 = 5_104_010;

pub(super) fn select_stage(weapon: &mut EquippedWeapon, elapsed: Duration) -> Option<()> {
    let config = &mut weapon.config;
    if weapon.weapon_type_id != BLOCK || config.component() != Some("skill_charge_bow_car") {
        return None;
    }
    let mut tier = 0;
    for index in 1..=3 {
        if elapsed.as_secs_f32() >= *config.charge_time.get(&index.to_string())? {
            tier = index;
        }
    }
    let actions = config.start_action.get(tier.to_string())?;
    let expected = format!("emit_{BLOCK}_{tier}");
    if actions.get(0)?.as_str()? != expected {
        return None;
    }
    config.start_action = actions.clone();
    Some(())
}


