//! Original garage blueprint synchronization contract.

use crate::fields::{self, FieldError};
use crate::wire;

/// An already encoded original `blueprint_static_data` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlueprintRecord {
    pub id: u32,
    pub native_data: Vec<u8>,
}

pub fn record_from_blueprint(
    plan: &crate::trial_messages::BlueprintData,
) -> Result<BlueprintRecord, FieldError> {
    let static_plan = crate::trial_messages::StaticBlueprintData::from_blueprint(plan);
    Ok(BlueprintRecord {
        id: plan.id,
        native_data: crate::trial_messages::encode_blueprint_static_data(&static_plan)?,
    })
}

/// Game1251 success response contains the same static record stored for 1258.
pub fn encode_save_blueprint_response(record: &BlueprintRecord) -> Vec<u8> {
    let mut out = wire::encode_message_id(1251).expect("constant original message ID");
    out.push(1);
    out.extend(fields::encode_u32(0));
    out.extend_from_slice(&record.native_data);
    out
}

pub const SINGLE_WONDER_GARAGE_MODE: u32 = 2;
pub const SINGLE_WONDER_SLOT_COUNT: u32 = 120;

const SINGLE_WONDER_EXTENDED_FIRST: u32 = 10_200;
const SINGLE_WONDER_EXTENDED_LAST: u32 = 10_220;

/// Native slots 1..99 keep the recovered `id / 100` rule. The single-player
/// Wonder garage additionally owns 21 ids above the old numbering space, so
/// expanding it never consumes another garage's 1..99 slots.
pub fn garage_mode(id: u32) -> u32 {
    match id {
        0 => 3,
        SINGLE_WONDER_EXTENDED_FIRST..=SINGLE_WONDER_EXTENDED_LAST => {
            SINGLE_WONDER_GARAGE_MODE
        }
        _ => id / 100,
    }
}

pub fn single_wonder_slot_id(slot: u32) -> Option<u32> {
    match slot {
        1..=99 => Some(200 + slot),
        100..=120 => Some(10_100 + slot),
        _ => None,
    }
}

pub fn single_wonder_slot(id: u32) -> Option<u32> {
    match id {
        201..=299 => Some(id - 200),
        SINGLE_WONDER_EXTENDED_FIRST..=SINGLE_WONDER_EXTENDED_LAST => Some(id - 10_100),
        _ => None,
    }
}

pub fn encode_sync_blueprints(
    mode: u32,
    records: &[BlueprintRecord],
) -> Result<Vec<u8>, FieldError> {
    if records.len() >= 0x8000_0000 {
        return Err(FieldError::ArrayTooLong);
    }
    let mut out = wire::encode_message_id(1258).expect("constant original message ID");
    out.extend(fields::encode_u32(mode));
    out.extend(fields::encode_uleb32(records.len()));
    for record in records {
        out.extend_from_slice(&record.native_data);
    }
    Ok(out)
}

/// Mode is derived from a u32 slot divided by 100. Its upper bits are
/// unused. Mark only oversized replies, keeping each native record whole.
pub fn sync_pages(mode: u32, records: &[BlueprintRecord]) -> Result<Vec<Vec<u8>>, FieldError> {
    const FIRST: u32 = 1 << 30;
    const MORE: u32 = 1 << 29;
    const LAST: u32 = 1 << 28;
    // Game1258, mode and one count byte (at most 120 slots per garage).
    let mut pages = Vec::new();
    let mut start = 0;
    let mut bytes = 8;
    for (index, record) in records.iter().enumerate() {
        if bytes + record.native_data.len() > wire::MAX_BODY_SIZE {
            if index == start || record.native_data.len() + 8 > wire::MAX_BODY_SIZE {
                return Err(FieldError::ArrayTooLong);
            }
            let flag = if start == 0 { FIRST } else { MORE };
            pages.push(encode_sync_blueprints(mode | flag, &records[start..index])?);
            start = index;
            bytes = 8;
        }
        bytes += record.native_data.len();
    }
    let flag = if start == 0 { 0 } else { LAST };
    pages.push(encode_sync_blueprints(mode | flag, &records[start..])?);
    Ok(pages)
}


