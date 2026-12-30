//! Server-authoritative mortar bodies and native-client presentation after a
//! successful 3041.
//!
//! 4070's eight shots and four-tick spacing come from saved native actions.
//! The catalog's `skill_mortar.barrel_amount = 4` supplies the private-server
//! fallback for the other models. Only 4070 has enough samples to estimate
//! spread from the difference between the alarm direction and emitted force.
//!
//! The AI-facing variants (`1004070`, `1004072`, `5004071`) carry
//! `client_perform = 0` emit actions whose `destroy_server_emitter` atoms mean
//! the client expects the server to own the emitter. Their shield rows supply
//! the only original damage anchors: `attr_subshield_1004070 = 75` and, for
//! `emit_5004071`, `attr_subshield_4070 = 150`.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use super::{MunitionShell, MunitionVisual, RoomMunitions};
use crate::arena::combat::{
    ActionRecord, BarrelSnapshot, CombatCatalog, CombatRequest, EquippedWeapon, grid_position_key,
};
use crate::arena::{ArenaRoom, Participation};
use crate::arena_bots::BotFireIntent;
use crate::client_gameplay::ClientSnapshot;
use crate::munitions::{MunitionEngine, MunitionOrigin, MunitionSpec};
use crate::trial_messages::{BlueprintBlock, BlueprintData};

/// Existing private-server defaults. These are not recovered per-shot values.
pub(crate) fn compatibility_damage(weapon: u32) -> Option<u16> {
    // 4004072 has no recovered damage field. Reuse 4071's existing private
    // fallback; this is a compatibility value, not an original measurement.
    // The server-owned AI emitters fold into the same shield-row anchors as
    // their `emit_*` actions reference.
    let default_weapon = match weapon {
        4070 => 4070,
        4071 | 4004072 => 4071,
        1004070 | 1004071 | 1004072 => 1004070,
        5004071 => 5004071,
        _ => return None,
    };
    #[derive(serde::Deserialize)]
    struct Defaults {
        private_compatibility_defaults: BTreeMap<u32, u16>,
    }
    static DEFAULTS: OnceLock<Defaults> = OnceLock::new();
    let defaults = DEFAULTS.get_or_init(|| {
        serde_json::from_str(include_str!("../defaults/weapon_damage.json"))
        .expect("embedded mortar compatibility defaults are valid")
    });
    Some(
        *defaults
            .private_compatibility_defaults
            .get(&default_weapon)
            .expect("embedded mortar compatibility default is present"),
    )
}

/// Recovered mortar weapon rows, including the AI-facing `1004xxx` emitters.
pub(crate) fn is_mortar_weapon(weapon: u32) -> bool {
    matches!(
        weapon,
        4070 | 4071 | 4004072 | 1004070 | 1004071 | 1004072 | 5004071
    )
}

/// Inventory blocks whose fight row resolves to a recovered mortar weapon.
pub(crate) fn is_mortar_block(block_type: u32) -> bool {
    matches!(
        block_type,
        4070..=4072 | 1004070..=1004072 | 5004070 | 5004071 | 5014071
    )
}

fn session() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    loop {
        let value = NEXT.fetch_add(1, Ordering::Relaxed);
        if value != 0 {
            return value;
        }
    }
}

fn vector(value: [f32; 3]) -> rmpv::Value {
    rmpv::Value::Map(vec![
        ("custom_packb_type".into(), "vector".into()),
        (
            "value".into(),
            rmpv::Value::Array(value.into_iter().map(|v| f64::from(v).into()).collect()),
        ),
    ])
}

fn pack(fields: Vec<(rmpv::Value, rmpv::Value)>) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, &rmpv::Value::Map(fields))
        .expect("writing MsgPack to Vec cannot fail");
    bytes
}

pub(crate) struct PreparedMortar {
    owner: u64,
    block: u64,
    block_type: u32,
    weapon: u32,
    spec: MunitionSpec,
    frame_cnt: u32,
    hash: u32,
    skin: u32,
    position: [f32; 3],
    aim: [[f32; 3]; 4],
    forces: [[f32; 3]; 8],
    skill_id: u64,
    client_perform: bool,
    button_aggregate: Option<bool>,
    session: u32,
}

/// Validate the configured action and the current four fake-aim sockets.
/// Their positions are not used as the animated projectile spawn sockets.
pub(crate) fn prepare(
    catalog: &CombatCatalog,
    weapon: &EquippedWeapon,
    barrel: Option<&BarrelSnapshot>,
    block: &BlueprintBlock,
    plan: &BlueprintData,
    snapshot: ClientSnapshot,
    request: &CombatRequest,
    owner: u64,
) -> Option<PreparedMortar> {
    let CombatRequest::Skill { extra_kwargs, .. } = request else {
        return None;
    };
    let barrel = barrel?;
    if !(-1..=3).contains(&barrel.selected)
        || barrel.positions.len() != 4
        || !barrel.positions.iter().flatten().all(|axis| axis.is_finite())
    {
        return None;
    }
    prepare_volley(catalog, weapon, block, plan, snapshot, owner,
        barrel.directions.as_slice().try_into().ok()?,
        extra_kwargs.get("button_aggregate").and_then(serde_json::Value::as_bool))
}

pub(crate) fn venture_tower(block: u32) -> bool {
    matches!(block, 5004070 | 5004071 | 5014071)
}

// The tower has no client sending barrel transforms. Reuse the bot's
// gravity-compensated target and the installed mortar's action force units.
pub(crate) fn prepare_tower(
    catalog: &CombatCatalog,
    weapon: &EquippedWeapon,
    block: &BlueprintBlock,
    plan: &BlueprintData,
    snapshot: ClientSnapshot,
    intent: BotFireIntent,
) -> Option<PreparedMortar> {
    let grid = <[i16; 3]>::try_from(block.position.as_slice()).ok()?;
    let origin = super::block_world_position(snapshot, grid_position_key(grid));
    let target = intent.aim_point;
    let direction = [target.x - origin[0], target.y - origin[1], target.z - origin[2]];
    prepare_volley(catalog, weapon, block, plan, snapshot,
        intent.tank_guid, [direction; 4], None)
}

fn prepare_volley(
    catalog: &CombatCatalog,
    weapon: &EquippedWeapon,
    block: &BlueprintBlock,
    plan: &BlueprintData,
    snapshot: ClientSnapshot,
    owner: u64,
    directions: [[f32; 3]; 4],
    button_aggregate: Option<bool>,
) -> Option<PreparedMortar> {
    let weapon_id = weapon.weapon_type_id;
    if !is_mortar_block(block.block_type)
        || !is_mortar_weapon(weapon_id)
        || weapon.config.component() != Some("skill_mortar")
        || weapon.config.weapon_component.as_deref() != Some("weapon_mortar")
    {
        return None;
    }
    let travel = format!("travel_barrel_{weapon_id}");
    if !weapon
        .config
        .start_action
        .as_array()?
        .iter()
        .any(|name| name.as_str() == Some(travel.as_str()))
    {
        return None;
    }
    let action = catalog.actions.get(&format!("emit_{weapon_id}"))?;
    // `client_perform = 0` rows are the server-owned emitters: the client
    // never runs them locally, it only renders the 1042/110 lifecycle this
    // module publishes. `client_perform = 1` rows are echoed as 1038.
    let client_perform = action
        .get("client_perform")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if action.get("template")?.as_str()? != "emit" || client_perform > 1 {
        return None;
    }
    let mut aim = [[0.0; 3]; 4];
    for (index, slot) in aim.iter_mut().enumerate() {
        let direction = directions[index];
        let length = direction.iter().map(|axis| axis * axis).sum::<f32>().sqrt();
        if !length.is_finite() || length <= 0.0 {
            return None;
        }
        *slot = direction.map(|axis| axis / length);
    }
    let grid = <[i16; 3]>::try_from(block.position.as_slice()).ok()?;
    let hash = grid_position_key(grid);
    let position = super::block_world_position(snapshot, hash);
    if !position.iter().all(|axis| axis.is_finite()) {
        return None;
    }
    let skin = plan
        .skin_plans
        .iter()
        .find(|skin| skin.block_hash_list.contains(&hash))
        .map_or(0, |skin| skin.skin_type);
    let mut equipped = weapon.clone();
    if equipped.config.damage.is_none() {
        equipped.config.damage = compatibility_damage(weapon_id);
    }
    // travel_barrel is a scheduler, not the moving body. Its persist_time
    // ends the salvo and must not expire a round still in flight.
    let mut spec = super::munition_spec(catalog, &equipped.config).ok()?;
    let body = catalog.emitter_profile_for_action(&format!("emit_{weapon_id}"))?;
    spec.speed = body.force? * super::BLOCK_SIZE;
    spec.gravity = body.gravity?;
    spec.lifetime = body.lifetime?;
    spec.max_range = body.max_range? * super::BLOCK_SIZE;
    spec.collision_radius = body.collider_radius?;
    let mut samples = [0u8; 48];
    if weapon_id == 4070 {
        getrandom::fill(&mut samples).map_err(|error| {
            eprintln!("cannot prepare mortar spread: {error}");
        }).ok()?;
    }
    let forces = salvo_forces(aim, spec.speed, &samples);
    Some(PreparedMortar {
        owner,
        block: block.id,
        block_type: block.block_type,
        weapon: weapon_id,
        spec,
        frame_cnt: snapshot.frame_cnt,
        hash,
        skin,
        position,
        aim,
        forces,
        skill_id: crate::world::next_entity_guid(),
        client_perform: client_perform == 1,
        button_aggregate,
        session: session(),
    })
}

// The largest of 81 residuals was 5.9514% of nominal force. The sampler is
// a fit, not the original RNG. Keep radius independent of yaw and elevation.
fn salvo_forces(aim: [[f32; 3]; 4], speed: f32, samples: &[u8; 48]) -> [[f32; 3]; 8] {
    std::array::from_fn(|i| {
        let unit = |j: usize| {
            let at = i * 6 + j * 2;
            f32::from(u16::from_le_bytes([samples[at], samples[at + 1]])) / 65536.0
        };
        let radius = 0.06 * unit(0);
        let (sin_yaw, cos_yaw) = (std::f32::consts::TAU * unit(1)).sin_cos();
        let (sin_pitch, cos_pitch) = (std::f32::consts::PI * (unit(2) - 0.5)).sin_cos();
        let offset = [cos_pitch * cos_yaw, sin_pitch, cos_pitch * sin_yaw];
        std::array::from_fn(|axis| speed * (aim[i % 4][axis] + radius * offset[axis]))
    })
}

fn actions(prepared: &PreparedMortar, index: u32) -> Vec<Vec<u8>> {
    let barrel = index % 4;
    let aim = prepared.aim[barrel as usize];
    let mut extra = vec![
        ("skill_id".into(), prepared.skill_id.into()),
        ("barrel_idx".into(), barrel.into()),
        ("block_type".into(), prepared.block_type.into()),
        ("weapon_type".into(), prepared.weapon.into()),
        ("weapon_hash".into(), prepared.hash.into()),
        ("skin_type".into(), prepared.skin.into()),
        ("pos".into(), vector(prepared.position)),
        ("weapon_pos".into(), vector(prepared.position)),
        ("shoot_dir".into(), vector(aim)),
    ];
    if let Some(value) = prepared.button_aggregate {
        extra.push(("button_aggregate".into(), value.into()));
    }
    let mut record = ActionRecord {
        action_type: format!("emit_{}", prepared.weapon).into_bytes(),
        attacker: prepared.owner,
        block_guid: prepared.block,
        emit_guid: 0,
        target: 0,
        session: prepared.session,
        extra_args: pack(extra),
        data: pack(vec![(
            "force".into(),
            vector(prepared.forces[index as usize]),
        )]),
    };
    let encode = |r: &ActionRecord| crate::arena_messages::combat_action(r)
        .expect("fixed mortar action is encodable");
    let mut frames = vec![encode(&record)];
    // All 81 captured 4070 shots share the same four-action sequence.
    if prepared.weapon == 4070 {
        record.data = pack(vec![("skin_type".into(), prepared.skin.into())]);
        for name in ["sfx_403005", "sfx_403011"] {
            record.action_type = name.as_bytes().to_vec();
            frames.push(encode(&record));
        }
        record.action_type = b"show_mortar_alarm_403012".to_vec();
        record.data = pack(vec![("dir".into(), vector(aim))]);
        frames.push(encode(&record));
    }
    frames
}

#[derive(Default)]
pub(crate) struct PendingMortars {
    volleys: Vec<PendingVolley>,
}

impl PendingMortars {
    pub(super) fn is_empty(&self) -> bool {
        self.volleys.is_empty()
    }
}

struct PendingVolley {
    prepared: PreparedMortar,
    index: u32,
    ticks_until_shot: u32,
}

fn volley_len(weapon: u32) -> u32 {
    if weapon == 4070 { 8 } else { 4 }
}

// Maintenance notes 3112 and 3118 give 6 metres then a 40% increase.
// Later releases changed damage and dispersion. This remains a private
// estimate for the full-effect 4070 only, not the projectile collider.
pub(super) const FULL_RADIUS: f32 = 8.4 * super::BLOCK_SIZE;
pub(super) const FULL_EFFECT_TIME: f32 = 0.75;

/// Every mortar has a server collision body. Only non-local emitters also
/// need the replicated visual lifecycle.
fn spawn_server_munition(
    munitions: &mut RoomMunitions,
    prepared: &PreparedMortar,
    index: u32,
) -> bool {
    // action_emit orients the projectile from the transmitted force, then
    // _bullet_shoot applies the configured speed along its unit direction.
    let force = prepared.forces[index as usize];
    let length = force.iter().map(|v| v * v).sum::<f32>().sqrt();
    let direction = force.map(|v| v / length);
    let rotation = super::player_emitter_rotation(direction);
    let guid = crate::world::next_entity_guid();
    let origin = MunitionOrigin {
        owner: prepared.owner,
        team: u32::MAX - prepared.owner as u32,
        weapon: u64::from(prepared.weapon),
        block: prepared.block,
    };
    let world = munitions.owners.entry(prepared.owner).or_default();
    let engine = world.engine.get_or_insert_with(|| {
        MunitionEngine::new(crate::arena::BOT_TICK_SECONDS).expect("fixed tick is positive")
    });
    let Ok((id, _)) = engine.fire(origin, prepared.spec, prepared.position, direction, None) else {
        return false;
    };
    let visual = MunitionVisual {
        grenade: None,
        guid,
        rotation,
        frame_cnt: prepared.frame_cnt.wrapping_add(index),
        ticks_since_update: 0,
        sent_rest: false,
        skin_type: prepared.skin,
    };
    let intent = BotFireIntent {
        shot_id: crate::bot_ai::ShotId(0),
        tank_guid: prepared.owner,
        block_guid: prepared.block,
        target_guid: 0,
        aim_point: crate::bot_ai::Vec3::new(
            prepared.position[0] + direction[0],
            prepared.position[1] + direction[1],
            prepared.position[2] + direction[2],
        ),
    };
    world.shells.insert(
        id,
        MunitionShell {
            muzzle: prepared.position,
            emitter_tier: None,
            intent,
            weapon_type: prepared.weapon,
            damage: super::shell_damage(&prepared.spec),
            core_damage: super::shell_damage(&prepared.spec),
            shield_damage: None,
            kind: prepared.spec.kind,
            blast_radius: 0.0,
            grenade_blast: None,
            block: prepared.block,
            visual: (!prepared.client_perform).then_some(visual),
        },
    );
    // Local emitters render from Game1038. The server still simulates their
    // contact, but must not create a second visible projectile.
    if prepared.client_perform {
        return true;
    }
    let action_id = format!("emit_{}", prepared.weapon);
    let extra = super::player_emitter_extra(prepared.button_aggregate);
    let Ok(create) = crate::arena_messages::create_emitter(&crate::arena_messages::EmitterCreate {
        guid,
        owner_id: prepared.owner,
        weapon_id: prepared.block,
        weapon_type: prepared.weapon,
        skin_type: prepared.skin,
        action_type_id: action_id.as_bytes(),
        combat_type: -1,
        pos: prepared.position,
        rot: rotation,
        extra_args: &extra,
    }) else {
        return false;
    };
    let pose = ClientSnapshot {
        frame_cnt: visual.frame_cnt,
        pos: prepared.position,
        rotation,
        velocity: direction.map(|axis| axis * prepared.spec.speed),
        angular_velocity: [0.0; 3],
        grounded: 0,
        in_contact: 0,
    };
    munitions.observer_frames.push((0, create));
    munitions
        .observer_frames
        .push((0, crate::arena_messages::physics_full(guid, &pose)));
    true
}

/// Return the first action immediately; the remaining catalog volley is
/// room-owned. Saved 4070 evidence fixes eight shots; 4071/4072 use the
/// recovered four-barrel skill property as an explicit private fallback.
pub(crate) fn fire(munitions: &mut RoomMunitions, prepared: PreparedMortar) -> Vec<Vec<u8>> {
    let first = actions(&prepared, 0);
    spawn_server_munition(munitions, &prepared, 0);
    if volley_len(prepared.weapon) > 1 {
        munitions.mortar_pending.volleys.push(PendingVolley {
            prepared,
            index: 1,
            // advance() runs before the physics step. The first invocation
            // still belongs to shot zero, so shot one starts on step five.
            ticks_until_shot: 5,
        });
    }
    first
}

/// Cancel pending shots when the firing player or mortar is no longer present.
pub(crate) fn advance(room: &mut ArenaRoom) {
    let volleys = std::mem::take(&mut room.munitions.mortar_pending.volleys);
    for mut volley in volleys {
        if volley.ticks_until_shot > 1 {
            volley.ticks_until_shot -= 1;
            room.munitions.mortar_pending.volleys.push(volley);
            continue;
        }
        let prepared = &mut volley.prepared;
        let position = if let Some(actor) = room.bots.actor(prepared.owner) {
            if room.combat_alive.get(&prepared.owner) == Some(&false)
                || !actor.blueprint().plan.iter().any(|block| {
                    block.id == prepared.block && block.block_type == prepared.block_type
                })
                || room.bots.health(prepared.owner)
                    .and_then(|health| health.get(&prepared.hash))
                    .is_none_or(|block| block.hp == 0)
            {
                continue;
            }
            super::block_world_position(actor.snapshot(), prepared.hash)
        } else {
            let Some(shooter) = room
                .members
                .values()
                .find(|member| member.player.id.get() as u64 == prepared.owner)
            else {
                continue;
            };
            if !shooter.entered
                || shooter.dismantled
                || shooter.participation != Participation::Combat
                || room.combat_alive.get(&prepared.owner) == Some(&false)
                || room
                    .infinite
                    .as_ref()
                    .and_then(|rules| rules.competitor(prepared.owner))
                    .is_some_and(|entry| !entry.alive)
                || !shooter.plan.plan.iter().any(|block| {
                    block.id == prepared.block && block.block_type == prepared.block_type
                })
                || shooter
                    .health
                    .get(&prepared.hash)
                    .is_none_or(|health| health.hp == 0)
            {
                continue;
            }
            super::block_world_position(shooter.snapshot, prepared.hash)
        };
        prepared.position = position;
        if !spawn_server_munition(&mut room.munitions, prepared, volley.index) {
            continue;
        }
        room.munitions
            .observer_frames
            .extend(actions(prepared, volley.index).into_iter().map(|frame| (0, frame)));
        volley.index += 1;
        if volley.index < volley_len(prepared.weapon) {
            volley.ticks_until_shot = 4;
            room.munitions.mortar_pending.volleys.push(volley);
        }
    }
}


