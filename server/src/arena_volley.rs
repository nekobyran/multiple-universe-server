//! Private room-scoped correlation of native NPC raycasts.
#[path = "arena_grenade.rs"]
pub(crate) mod grenade;
pub(crate) use grenade::LauncherShot;
#[path = "arena_projectile_scene.rs"]
pub(crate) mod projectile_scene;
#[path = "arena_mortar.rs"]
pub(crate) mod mortar;
#[path = "arena_tracker.rs"]
pub(crate) mod tracker;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::arena::combat::{
    BlockHealth, CombatCatalog, GrenadeBlast, SkillConfig, decode_grid_position_key,
};
use crate::arena::{ArenaRoom, HitOutcome, Participation};
use crate::arena_bot_runtime::BotProjectile;
use crate::arena_bots::BotFireIntent;
use crate::arena_messages::EmitterDestroyReason;
use crate::client_gameplay::ClientSnapshot;
use crate::munitions::{
    MunitionEngine, MunitionEvent, MunitionKind, MunitionOrigin, MunitionSpec,
    encode_bomb_drone_explode, encode_mine_explode,
};
use crate::munitions_scene::{MunitionScene, TankColliders, TriangleScene};

const RETAINED_VOLLEYS: usize = 4096;
const RETAINED_MISSILES: usize = 512;
pub const MARKER: &[u8] = b"_astracraft_volley_v1";
pub const EXTRA_KEY: &str = "astracraft_volley";

/// One blueprint grid cell is 10 scene units (`README` BLOCK_SIZE).
pub const BLOCK_SIZE: f32 = 10.0;
const GRENADE_SCENE_GRAVITY: f32 = 300.0;

                                                                               /// (`results[id=3204010]`): the 2023 player table's right row 12 gives 300
/// module / 300 core for 辉光, and the client's `attr_subshield_3204010=500`
/// plus the `10401` cannon icon fix the identity. The shared recovered table
/// does not carry this row yet, so consume the accepted value here; once
/// `weapon_damage.json` carries it, `config.damage` takes precedence.
const P1_3204010_DAMAGE: u16 = 300;

/// Blast envelope used for the server-authoritative missile explosion. The
/// recovered weapon rows carry no `explode_range` for the missile family, so
/// the private server settles one tank hull (four cells) around the last
/// client-reported flight sample instead of inventing per-missile numbers.
pub const MISSILE_BLAST_RADIUS: f32 = 4.0 * BLOCK_SIZE;

/// One tank's live blocks already placed in world space, plus the bounds of
/// their centres grown by half a cell. Built once per tick so each shell only
/// does a segment test instead of re-decoding and re-rotating every block.
struct TankCollider {
    guid: u64,
    team: Option<u8>,
    low: [f32; 3],
    high: [f32; 3],
    blocks: Vec<(u32, [f32; 3])>,
}

fn push_collider(
    out: &mut Vec<TankCollider>,
    guid: u64,
    team: Option<u8>,
    eligible: bool,
    snapshot: ClientSnapshot,
    health: &BTreeMap<u32, BlockHealth>,
    rotary: Option<&crate::identity::identity_rotary::RotaryVehicle>,
) {
    if !eligible {
        return;
    }
    let mut blocks = Vec::with_capacity(health.len());
    let mut low = [f32::INFINITY; 3];
    let mut high = [f32::NEG_INFINITY; 3];
    for (key, block) in health {
        if block.hp == 0 {
            continue;
        }
        let center = rotary.and_then(|state| state.block_world_position(snapshot, *key))
            .unwrap_or_else(|| block_world_position(snapshot, *key));
        for axis in 0..3 {
            low[axis] = low[axis].min(center[axis] - BLOCK_SIZE * 0.5);
            high[axis] = high[axis].max(center[axis] + BLOCK_SIZE * 0.5);
        }
        blocks.push((*key, center));
    }
    if !blocks.is_empty() {
        out.push(TankCollider {
            guid,
            team,
            low,
            high,
            blocks,
        });
    }
}

/// Snapshot of every tank the shells can hit this tick, in the original
/// member-then-bot order that resolves exact-distance ties.
fn tank_colliders(room: &ArenaRoom) -> Vec<TankCollider> {
    let alive = |guid: u64| {
        room.infinite
            .as_ref()
            .and_then(|rules| rules.competitor(guid))
            .is_none_or(|entry| entry.alive)
    };
    let mut out = Vec::new();
    for (ticket, member) in &room.members {
        let guid = member.player.id.get() as u64;
        let eligible = member.entered
            && !member.dismantled
            && member.participation == Participation::Combat
            && alive(guid)
            && room.combat_alive.get(&guid) != Some(&false);
        push_collider(
            &mut out,
            guid,
            room.combat_teams.get(&guid).copied(),
            eligible,
            member.snapshot,
            &member.health,
            room.rotary.get(ticket),
        );
    }
    for guid in room.bots.guids() {
        let Some(actor) = room.bots.actor(guid) else {
            continue;
        };
        let Some(health) = room.bots.health(guid) else {
            continue;
        };
        let eligible =
            actor.is_alive() && alive(guid) && room.combat_alive.get(&guid) != Some(&false);
        push_collider(
            &mut out,
            guid,
            room.combat_teams.get(&guid).copied(),
            eligible,
            actor.snapshot(),
            health,
            None,
        );
    }
    out
}

/// Closest approach of one shell segment to a block centre, or `None` when the
/// segment misses the block's half-cell envelope.
fn segment_block(
    start: [f32; 3],
    step: [f32; 3],
    length2: f32,
    center: [f32; 3],
) -> Option<(f32, [f32; 3])> {
    let t = if length2 == 0.0 {
        0.0
    } else {
        let along = (0..3)
            .map(|i| (center[i] - start[i]) * step[i])
            .sum::<f32>()
            / length2;
        along.clamp(0.0, 1.0)
    };
    let point: [f32; 3] = std::array::from_fn(|i| start[i] + step[i] * t);
    let d2: f32 = (0..3).map(|i| (center[i] - point[i]).powi(2)).sum();
    (d2 <= (BLOCK_SIZE * 0.5).powi(2)).then_some((t, point))
}

/// Conservative slab test: the segment `start + step * t`, `t` in `[0, 1]`,
/// intersects the axis-aligned box. A block hit implies a box hit, so a false
/// result can safely skip every block of the tank.
fn segment_hits_aabb(start: [f32; 3], step: [f32; 3], low: [f32; 3], high: [f32; 3]) -> bool {
    let mut enter = 0.0f32;
    let mut exit = 1.0f32;
    for axis in 0..3 {
        if step[axis].abs() <= f32::EPSILON {
            if start[axis] < low[axis] || start[axis] > high[axis] {
                return false;
            }
        } else {
            let inv = 1.0 / step[axis];
            let near = (low[axis] - start[axis]) * inv;
            let far = (high[axis] - start[axis]) * inv;
            enter = enter.max(near.min(far));
            exit = exit.min(near.max(far));
            if enter > exit {
                return false;
            }
        }
    }
    true
}

#[derive(Clone, Copy)]
pub enum EmitterTier {
    Bow(u8),
    GlowNear,
    GlowFar,
}

impl EmitterTier {
    pub(super) fn glow(muzzle: [f32; 3], center: [f32; 3]) -> Self {
        let distance_sq = (0..3).map(|i| (center[i] - muzzle[i]).powi(2)).sum::<f32>();
        if distance_sq < (2500.0_f32 * 0.32).powi(2) { Self::GlowNear } else { Self::GlowFar }
    }
}

/// One shell after the room's munition step. The legacy correlation pellet and
/// the authoritative engine shot both report through this shape, so the
/// identity layer settles them with one code path.
pub struct BotShellHit {
    pub emitter_tier: Option<EmitterTier>,
    pub intent: BotFireIntent,
    pub weapon_type: u32,
    pub damage: u16,
    pub position: [f32; 3],
    /// The damage was already attenuated from the real world impact point.
    /// The identity layer must not enqueue another direct-hit splash.
    pub area: bool,
    /// Snapshot at collision time. A sibling round exhausting a live barrier
    /// later in this batch must not turn this contact into a generator hit.
    pub(crate) generator_hull: bool,
}

impl BotShellHit {
    fn from_projectile(projectile: BotProjectile) -> Self {
        Self {
            intent: projectile.intent,
            emitter_tier: None,
            weapon_type: projectile.weapon_type,
            damage: projectile.damage,
            position: projectile.position,
            area: false,
            generator_hull: false,
        }
    }
}

/// Advance grenade shells against the current live block positions, not the
/// positions predicted when the robot fired. A shell stops on scene geometry.
pub fn advance_bot_projectiles(
    room: &mut ArenaRoom,
    geometry: &crate::arena_geometry::ArenaGeometry,
) -> Vec<(BotShellHit, Option<(u64, u32)>)> {
    if room.bots.projectiles.is_empty() {
        return Vec::new();
    }
    let mut complete = Vec::new();
    let mut flying = Vec::new();
    // Every shell in this tick shares one transformed block table.
    let tanks = tank_colliders(room);
    for mut shell in std::mem::take(&mut room.bots.projectiles) {
        let gravity = room.bots.projectile_gravity(shell.weapon_type);
        let start = shell.position;
        // The first-stage 1004021 uses its recovered 35-unit acquisition
        // distance. Do not let a partial last simulation tick extend it.
        let step_seconds = if room.bots.first_stage_npc() == Some(shell.intent.tank_guid)
            && shell.weapon_type == 1_004_021
        {
            crate::arena::BOT_TICK_SECONDS.min(shell.remaining.max(0.0))
        } else {
            crate::arena::BOT_TICK_SECONDS
        };
        let step = shell.velocity.map(|v| v * step_seconds);
        let end = std::array::from_fn(|i| start[i] + step[i]);
        let length2: f32 = step.iter().map(|v| v * v).sum();
        let shooter_team = room.combat_teams.get(&shell.intent.tank_guid).copied();
        let mut closest: Option<(f32, u64, u32, [f32; 3])> = None;
        for tank in &tanks {
            if tank.guid == shell.intent.tank_guid
                || tank.team.zip(shooter_team).is_some_and(|(a, b)| a == b)
                || !segment_hits_aabb(start, step, tank.low, tank.high)
            {
                continue;
            }
            for (key, center) in &tank.blocks {
                if let Some((t, point)) = segment_block(start, step, length2, *center) {
                    if closest.as_ref().is_none_or(|entry| t < entry.0) {
                        closest = Some((t, tank.guid, *key, point));
                    }
                }
            }
        }
        if let Some((_, guid, key, point)) = closest {
            if geometry.line_of_sight(start, point) == Some(true) {
                shell.position = point;
                let mut hit = BotShellHit::from_projectile(shell);
                hit.generator_hull = room.block_type_of(guid, key)
                    .is_some_and(|kind| room.generator_exposed(guid, key, kind));
                complete.push((hit, Some((guid, key))));
                continue;
            }
        }
        shell.position = end;
        shell.velocity[1] -= gravity * crate::arena::BOT_TICK_SECONDS;
        shell.remaining -= crate::arena::BOT_TICK_SECONDS;
        if shell.remaining <= 0.0 || geometry.line_of_sight(start, end) != Some(true) {
            complete.push((BotShellHit::from_projectile(shell), None));
        } else {
            flying.push(shell);
        }
    }
    room.bots.projectiles = flying;
    complete
}

/// Why a recovered weapon row cannot produce an authoritative munition.
///
/// The field name is the recovered catalog key that the row does not carry.
/// A blocked row keeps the previous ad-hoc behaviour instead of inventing a
/// value: the bomb-projector family states `muzzle_velocity`/`max_distance`
/// but no HP damage at all, and `damage_4100_*` action rows only carry
/// `drop_impulse`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MunitionBlocked {
    pub weapon: u32,
    pub field: &'static str,
}

/// One live engine munition, correlated back to the robot shot and the block
/// that fired it.
struct MunitionShell {
    muzzle: [f32; 3],
    emitter_tier: Option<u8>,
    intent: BotFireIntent,
    weapon_type: u32,
    damage: u16,
    /// Recovered core and shield columns for the blast/impact route. A core
    /// block takes `core_damage` instead of the module column (e.g. 3204020
    /// 450 vs 300); an ordinary shield block takes `shield_damage`.
    core_damage: u16,
    shield_damage: Option<u16>,
    kind: MunitionKind,
    /// Engine envelope, retained for non-grenade projectile behavior.
    blast_radius: f32,
    /// Only a catalog-confirmed grenade uses radial attenuation on a world
    /// collision. The identity layer resolves the same `damage_<weapon>_0`
    /// row.
    grenade_blast: Option<GrenadeBlast>,
    /// GUID of the firing block, used by Game349/2176 `emitter_id`.
    block: u64,
    visual: Option<MunitionVisual>,
}

#[derive(Clone, Copy)]
struct MunitionVisual {
    grenade: Option<LauncherShot>,
    guid: u64,
    rotation: [f32; 4],
    frame_cnt: u32,
    sync_phase: u8,
    sent_rest: bool,
    skin_type: u32,
}

/// A grenade has a single trajectory, but the receiver's distance sets the
/// native interpolation interval. Keep the first full pose separate.
pub(crate) struct GrenadePose {
    guid: u64,
    pose: ClientSnapshot,
    phase: u8,
    stopped: bool,
}

impl GrenadePose {
    pub(crate) fn for_viewer(&self, viewer: [f32; 3]) -> Option<Vec<u8>> {
        // The five 4100 traces separate all 8,662 follow-up poses at
        // 100 and 1,000 units in 3D, including shots seen by their owner.
        let distance_sq: f32 = self.pose.pos.iter().zip(viewer)
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        let interval = if distance_sq < 100.0 * 100.0 {
            1
        } else if distance_sq < 1_000.0 * 1_000.0 {
            3
        } else {
            6
        };
        // A sleeping body has no later movement update to correct a client
        // still interpolating the last roll.
        (self.stopped || self.phase % interval == 0)
            .then(|| crate::arena_messages::physics_interval(self.guid, &self.pose, interval))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PlayerEmitterVisual<'a> {
    pub(crate) shot: Option<LauncherShot>,
    action_id: &'a [u8],
    frame_cnt: u32,
    skin_type: u32,
    button_aggregate: Option<bool>,
}

impl MunitionShell {
    fn hit(&self, position: [f32; 3]) -> BotShellHit {
        BotShellHit {
            emitter_tier: self.emitter_tier.map(EmitterTier::Bow),
            intent: self.intent,
            weapon_type: self.weapon_type,
            damage: self.damage,
            position,
            area: false,
            generator_hull: false,
        }
    }

    fn blast_hit(&self, position: [f32; 3], damage: u16) -> BotShellHit {
        let mut hit = self.hit(position);
        hit.damage = damage;
        hit.area = true;
        hit
    }
}

#[derive(Default)]
struct OwnerMunitions {
    engine: Option<MunitionEngine>,
    shells: BTreeMap<crate::munitions::MunitionId, MunitionShell>,
}

/// Room-owned munition worlds, one fixed-step engine per firing tank.
///
/// The engine needs the scene to answer "what is behind this tank", and a
/// shell that leaves its own barrel immediately touches its own hull. One
/// engine per owner lets each shooter skip exactly one tank while every other
/// tank stays hittable by every other shell.
#[derive(Default)]
pub struct RoomMunitions {
    mesh: Option<Arc<TriangleScene>>,
    /// `(geometry address, vertex count, index count)` of the cached mesh.
    mesh_key: Option<(usize, usize, usize)>,
    /// Diagnostics: how many `TriangleScene` indexes were built for this room.
    pub mesh_builds: usize,
    owners: BTreeMap<u64, OwnerMunitions>,
    /// Match each grenade create to the first pose produced by the engine.
    /// Close-range hits have a create and a deletion but no live pose.
    grenade_starts: BTreeMap<u64, Vec<u8>>,
    pub(crate) grenade_poses: Vec<GrenadePose>,
    pub(crate) tracker_pending: tracker::PendingTrackers,
    pub(crate) mortar_pending: mortar::PendingMortars,
    /// Terminal Game349/2176 frames produced by this step.
    pub frames: Vec<Vec<u8>>,
    /// Entity pose and deletion frames paired with the owner to exclude.
    /// The caller drains this queue after every room tick.
    pub observer_frames: Vec<(u64, Vec<u8>)>,
    /// Last blocked field per weapon row; the identity layer logs the first
    /// occurrence and keeps the legacy path running.
    pub blocked: BTreeMap<u32, &'static str>,
}

impl RoomMunitions {
    pub fn live_count(&self) -> usize {
        self.owners
            .values()
            .filter_map(|owner| owner.engine.as_ref())
            .map(MunitionEngine::live_count)
            .sum()
    }

    pub fn needs_tick(&self) -> bool {
        self.live_count() > 0 || !self.tracker_pending.is_empty() || !self.mortar_pending.is_empty()
    }

    /// Record why a weapon row stayed on the legacy path.
    pub fn block(&mut self, weapon: u32, field: &'static str) {
        self.blocked.insert(weapon, field);
    }

    pub(crate) fn ensure_mesh(
        &mut self,
        geometry: &crate::arena_geometry::ArenaGeometry,
    ) -> Option<Arc<TriangleScene>> {
        // The cache must be checked before anything touches the mesh data:
        // a room with live munitions steps this on every 30 Hz tick.
        let (vertices, indices) = geometry.triangle_slices();
        let known = geometry.known_bounds();
        let key = (
            std::ptr::from_ref(geometry) as usize,
            vertices.len(),
            indices.len(),
        );
        if self.mesh_key == Some(key)
            && let Some(mesh) = &self.mesh
        {
            return Some(Arc::clone(mesh));
        }
        let domain = crate::munitions::Bounds {
            min: known.min,
            max: known.max,
        };
        let scene = TriangleScene::from_triangles(vertices, indices, domain).ok()?;
        let mesh = Arc::new(scene);
        self.mesh = Some(Arc::clone(&mesh));
        self.mesh_key = Some(key);
        self.mesh_builds += 1;
        Some(mesh)
    }
}

/// Build a `MunitionSpec` from one recovered weapon row.
///
/// The bow uses the impact action of the selected charge stage. Its private
/// HP calibration is distinct from the emitter's original shield attribute.
pub fn munition_spec(
    catalog: &CombatCatalog,
    config: &SkillConfig,
) -> Result<MunitionSpec, &'static str> {
    let damage = match config.damage.filter(|damage| *damage > 0) {
        Some(damage) => damage,
        None if config.type_id == Some(3_204_010) => P1_3204010_DAMAGE,
        // Preserve the private grenade HP setting for the survival variants.
        // No original survivor hull column is available. Shields are separate.
        None if config.is_bomb_projector()
            && matches!(config.type_id, Some(5_004_100 | 5_004_101 | 1_004_100)) =>
        {
            crate::arena::combat::BOT_GRENADE_DAMAGE
        }
        None if config.type_id.is_some_and(player_projectile_without_damage_value) => {
            let emitter = catalog.emitter_action_id_for(config).ok_or("bow emitter")?;
            let action = catalog.emitter_hit_action_id(emitter, config.type_id.ok_or("bow skill")?)
                .ok_or("bow impact")?;
            catalog.action_damage(action.as_bytes()).ok_or("bow damage")?.damage_vs_module
        }
        None => return Err("damage"),
    };
    let component = config.weapon_component.as_deref();
    let skill = config.component.as_deref().or(config.skill_type.as_deref());
    let emitter = catalog.emitter_profile(config);
    // The venture charge bow inherits component_weapon._bullet_shoot.
    // Its 50/60/70/100 force and 500 range use the same scale as 5104011.
    let projectile = component == Some("weapon_projectile") || skill == Some("skill_charge_bow_car");
    let grenade = config.is_bomb_projector();
    let kind = match component {
        Some("weapon_projectile") if grenade => MunitionKind::Grenade,
        Some("weapon_bomb_drone") => MunitionKind::BombDrone,
        Some("weapon_missile") => return Err("missile_path"),
        _ if skill == Some("skill_minelayer") => {
            // A mine needs `arm_delay` and `trigger_radius`; neither row has
            // them, and a zero radius would arm a dud that never triggers.
            return Err("arm_delay");
        }
        _ if emitter.and_then(|row| row.geom_type) == Some(3) => MunitionKind::Mine,
        _ => MunitionKind::LineProjectile,
    };
    let bomb_drone = kind == MunitionKind::BombDrone;
    let emitter_force = emitter.and_then(|row| row.force);
    // `component_weapon_projectile._bullet_shoot` reads the emitted action's
    // force, multiplies it by TANK_LEN_SCALE (10.0), then adds the inherited
    // vehicle velocity. The skill row's muzzle_velocity is converted by the
    // same scale in its aiming trajectory. Use the moving body's action first
    // for every projectile row, not only the 4100 grenade family.
    let speed = if projectile {
        emitter_force.or(config.muzzle_velocity)
    } else {
        config.muzzle_velocity.or(emitter_force)
    }
    .filter(|speed| *speed > 0.0)
    .ok_or("muzzle_velocity")?;
    let emitter_range = emitter.and_then(|row| row.max_range);
    let max_range = if projectile {
        emitter_range.or(config.max_distance)
    } else {
        config.max_distance.or(emitter_range)
    }
    .filter(|range| *range > 0.0)
    .ok_or("max_distance")?;
    // The emitter row is the body that actually moves; the skill row can
    // carry a launcher default (`12030` has 0 there while `emit_12030` has
    // 50). Prefer a positive body gravity, then the skill value.
    let emitter_gravity = emitter.and_then(|row| row.gravity);
    let gravity = if grenade {
        emitter_gravity.unwrap_or(GRENADE_SCENE_GRAVITY)
    } else {
        emitter_gravity
            .filter(|gravity| *gravity > 0.0)
            .or(config.custom_gravity)
            .unwrap_or(0.0)
    };
    if !gravity.is_finite() || gravity < 0.0 {
        return Err("custom_gravity");
    }
    let kind = if kind == MunitionKind::LineProjectile && gravity > 0.0 {
        MunitionKind::MortarArc
    } else {
        kind
    };
    let emitter_lifetime = emitter.and_then(|row| row.lifetime);
    let lifetime = if projectile {
        emitter_lifetime.or(config.persist_time)
    } else {
        config.persist_time.or(emitter_lifetime)
    }
    .filter(|lifetime| lifetime.is_finite() && *lifetime > 0.0)
    .unwrap_or(0.0);
    // Native projectile and bomb-drone actions inherit
    // `component_weapon.action_emit -> _bullet_shoot`. Both read the emitted
    // action's force and maximum range in blueprint cells and convert them to
    // scene units with the same 10.0 scale.
    let distance_scale = if projectile || bomb_drone { BLOCK_SIZE } else { 1.0 };
    // `emit_*.geom.size` is the body collider, not an explosion radius. The
    // Bow bodies do not use a general explosion. Glow applies its separate
    // near/far overlap at impact, never a second engine explosion.
    let no_splash = bomb_drone || config.type_id.is_some_and(player_projectile_no_engine_blast);
    Ok(MunitionSpec {
        kind,
        damage: f32::from(damage),
        speed: speed * distance_scale,
        gravity,
        max_range: max_range * distance_scale,
        lifetime,
        // `emit_3204020.geom.size` is the body collider, not an explosion
        // radius. No radius was recovered for the drone, so only a direct
        // hit may settle damage.
        blast_radius: if no_splash {
            0.0
        } else {
            catalog.blast_radius(config).unwrap_or(0.0)
        },
        turn_rate: if bomb_drone {
            emitter.and_then(|row| row.max_steering_v).unwrap_or(0.0)
        } else {
            0.0
        },
        thrust: if bomb_drone {
            emitter.and_then(|row| row.thrust).unwrap_or(0.0)
        } else {
            0.0
        },
        drag: if bomb_drone {
            emitter.and_then(|row| row.drag).unwrap_or(0.0)
        } else if config.skill_type.as_deref() == Some("skill_turret_bomb") {
            // 12030 retains 0.98 after gravity on each recorded physics tick.
            0.6
        } else {
            0.0
        },
        mass: if bomb_drone {
            emitter.and_then(|row| row.mass).unwrap_or(0.0)
        } else {
            0.0
        },
        // `collider_radius` is only populated for a recovered type-0
        // projectile body. It describes the moving body itself, so it applies
        // to every projectile kind that carries one rather than only to the
        // bounced 4100 family. Point bodies and type-1/type-3 rows keep zero.
        collision_radius: emitter
            .and_then(|row| row.collider_radius)
            .unwrap_or(0.0),
        ..MunitionSpec::NONE
    })
}

fn shell_damage(spec: &MunitionSpec) -> u16 {
    spec.damage.round().clamp(0.0, f32::from(u16::MAX)) as u16
}

/// Accepted room-owned projectile blocks, including the two inventory variants
/// that equip the original 4100/4101 player skills. `3204010` consumes its
/// P1-accepted value, `1004043` resolves the tier-2 午夜派对 alias row (240)
/// and `5004041` the tier-1 PvE row (200). The venture bows have no
/// recovered module HP number.
pub fn player_authoritative_projectile(block_type: u32) -> bool {
    matches!(
        block_type,
        4100..=4102
            | 4_004_102
            | 1_004_100
            | 1_004_101
            | 5_004_100
            | 5_004_101
            | 3_204_020
            | 1_004_043
            | 5_004_041
            | 3_204_010
            | 5_104_010 | 5_104_011
    )
}

/// Neither bow has a single weapon-wide HP number. Only the impact action
/// selected for a particular shot has a private damage profile.
pub fn player_projectile_without_damage_value(block_type: u32) -> bool {
    matches!(block_type, 5_104_010 | 5_104_011)
}

/// These rows must never interpret the collider size as the blast radius.
fn player_projectile_no_engine_blast(block_type: u32) -> bool {
    player_projectile_without_damage_value(block_type)
        || matches!(block_type, 3_204_010 | 1_004_043 | 5_004_041)
}

/// `1004043`/`5004041` name only `persist_*` in `start_action`; the native
/// body is the `emit_<type_id>` row. Other persist rows keep their previous
/// behavior.
pub fn player_projectile_emit_fallback(block_type: u32) -> bool {
    matches!(block_type, 1_004_043 | 5_004_041)
}

pub(crate) fn player_emitter_for_member(
    player: u64,
    catalog: &CombatCatalog,
    weapon: &crate::arena::combat::EquippedWeapon,
    barrel: Option<&crate::arena::combat::BarrelSnapshot>,
    mount: Option<[f32; 3]>,
    authoritative: bool,
) -> Option<([f32; 3], [f32; 3], Vec<u8>)> {
    let barrel = barrel?;
    let server_block_center = if authoritative { Some(mount?) } else { None };
    let action = catalog.emitter_action_id_for(&weapon.config)?;
    let emitter = catalog.attack_emitter(&weapon.config)?;
    let speed = emitter
        .force
        .or(weapon.config.muzzle_velocity)
        .map(|speed| speed * BLOCK_SIZE)
        .filter(|speed| speed.is_finite() && *speed > 0.0)?;
    let (position, direction) = if authoritative
        && (weapon.config.is_bomb_projector() || weapon.weapon_type_id == 3_204_010)
    {
        crate::arena::combat::skill_emitter::SkillEmitter::checked_barrel_pose(
            barrel, barrel.selected_or_only()?, server_block_center?,
        )?
    } else {
        let index = usize::try_from(barrel.selected).unwrap_or(0);
        let reported_position = *barrel.positions.get(index)?;
        let position = server_block_center.unwrap_or(reported_position);
        let direction = *barrel.directions.get(index)?;
        let length = direction.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !length.is_finite() || length == 0.0
            || !reported_position.iter().all(|value| value.is_finite())
            || !position.iter().all(|value| value.is_finite())
        {
            return None;
        }
        let direction = direction.map(|value| value / length);
        (std::array::from_fn(|axis| position[axis] + direction[axis] * 5.0), direction)
    };
    let impulse = direction.map(|value| value * speed);
    let frame = crate::arena_messages::projectile_fire(
        player,
        weapon.weapon_type_id,
        action,
        weapon.block_guid,
        position,
        impulse,
    )
    .ok()?;
    Some((position, direction, frame))
}

/// Rotation that points local +Z along the validated barrel direction.
/// The no-roll yaw/pitch form matches all 27 recovered 4100 observations.
pub(crate) fn player_emitter_rotation(direction: [f32; 3]) -> [f32; 4] {
    let yaw = direction[0].atan2(direction[2]);
    let pitch = -direction[1].clamp(-1.0, 1.0).asin();
    let (sy, cy) = (yaw * 0.5).sin_cos();
    let (sx, cx) = (pitch * 0.5).sin_cos();
    [cy * sx, sy * cx, -sy * sx, cy * cx]
}

/// Scene.create_emitter reads only this optional key from the decoded map.
/// Do not fabricate the other action-specific fields observed in a full trace.
pub(crate) fn player_emitter_extra(button_aggregate: Option<bool>) -> Vec<u8> {
    match button_aggregate {
        Some(value) => {
            let mut out = vec![0x81, 0xb0];
            out.extend_from_slice(b"button_aggregate");
            out.push(if value { 0xc3 } else { 0xc2 });
            out
        }
        None => vec![0x80],
    }
}

/// The native scene indexes the emitter skill and action independently.
/// In particular, inventory block 4102 resolves to skill 4004102.
pub(crate) fn player_emitter_visual<'a>(
    authoritative: bool,
    catalog: &'a CombatCatalog,
    block: &crate::trial_messages::BlueprintBlock,
    plan: &crate::trial_messages::BlueprintData,
    weapon: &'a crate::arena::combat::EquippedWeapon,
    request: &crate::arena::combat::CombatRequest,
    frame_cnt: u32,
    mount: Option<(u32, [f32; 3])>,
    barrel: Option<&crate::arena::combat::BarrelSnapshot>,
    launch: Option<&([f32; 3], [f32; 3], Vec<u8>)>,
) -> Option<PlayerEmitterVisual<'a>> {
    let projectile_body = matches!(
        weapon.config.component(),
        Some("skill_bomb_projector" | "skill_bomb_drone" | "skill_charge_bow_car")
    ) || weapon.config.weapon_component.as_deref()
        == Some("weapon_projectile");
    if !authoritative || !projectile_body {
        return None;
    }
    let action_id = catalog.emitter_action_id_for(&weapon.config)?.as_bytes();
    let skin_type = <[i16; 3]>::try_from(block.position.as_slice())
        .ok()
        .map(crate::arena::combat::grid_position_key)
        .and_then(|key| {
            plan.skin_plans
                .iter()
                .find(|skin| skin.block_hash_list.contains(&key))
        })
        .map_or(0, |skin| skin.skin_type);
    let button_aggregate = match request {
        crate::arena::combat::CombatRequest::Skill { extra_kwargs, .. } => extra_kwargs
            .get("button_aggregate")
            .and_then(serde_json::Value::as_bool),
        _ => None,
    };
    let shot = if weapon.config.is_bomb_projector() || weapon.weapon_type_id == 3_204_010 {
        let (hash, mount) = mount?;
        let (position, direction, _) = launch?;
        Some(LauncherShot::new(
            block.block_type, weapon.weapon_type_id, hash, mount,
            barrel?.selected_or_only()? as u32, *position, *direction,
            skin_type, button_aggregate,
        ))
    } else {
        None
    };
    Some(PlayerEmitterVisual {
        shot,
        action_id,
        frame_cnt,
        skin_type,
        button_aggregate,
    })
}

/// Fire one robot shot through the authoritative engine.
///
/// `aim` is the intent's aim *point*, so the launch direction is taken from the
/// barrel, exactly like the native 3040 report. Returns the spec that was used
/// so the caller can log the real row values.
pub fn fire_bot_munition(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    config: &SkillConfig,
    intent: BotFireIntent,
    block: u64,
    weapon_type: u32,
    position: [f32; 3],
    aim: [f32; 3],
) -> Result<MunitionSpec, &'static str> {
    let team = munition_team(room, intent.tank_guid);
    let direction = std::array::from_fn(|axis| aim[axis] - position[axis]);
    fire_munition(
        &mut room.munitions,
        catalog,
        config,
        intent,
        block,
        weapon_type,
        team,
        position,
        direction,
        None,
    )
}

/// Start an autonomous bomb-projector shot and announce its muzzle flash.
///
/// A `None` batch means the same authoritative shot was started without
/// an emitter and the caller must announce it through the legacy Game1020.
pub(crate) fn fire_bot_munition_with_visual(
    room: &mut ArenaRoom,
    catalog: &CombatCatalog,
    config: &SkillConfig,
    intent: BotFireIntent,
    block: u64,
    weapon_type: u32,
    position: [f32; 3],
    aim: [f32; 3],
    frame_cnt: u32,
    skin_type: u32,
) -> Result<(MunitionSpec, Option<Vec<Vec<u8>>>), &'static str> {
    let direction = std::array::from_fn::<_, 3, _>(|axis| aim[axis] - position[axis]);
    let length =
        (direction[0] * direction[0] + direction[1] * direction[1] + direction[2] * direction[2])
            .sqrt();
    if !config.is_bomb_projector()
        || config.emitter_action_id().is_none()
        || !length.is_finite()
        || length <= 1.0e-6
        || !position.iter().all(|value| value.is_finite())
    {
        return fire_bot_munition(
            room,
            catalog,
            config,
            intent,
            block,
            weapon_type,
            position,
            aim,
        )
        .map(|spec| (spec, None));
    }

    let normalized = direction.map(|value| value * (1.0 / length));
    let rotation = player_emitter_rotation(normalized);
    let owner = intent.tank_guid;
    let plan = room.bots.actor(owner).map(|bot| bot.blueprint()).or_else(|| {
        room.members.values()
            .find(|member| member.player.id.get() as u64 == owner)
            .map(|member| &member.plan)
    }).ok_or("owner")?;
    let gun = plan.plan.iter().find(|gun| gun.id == block).ok_or("weapon_block")?;
    let grid = <[i16; 3]>::try_from(gun.position.as_slice()).map_err(|_| "weapon_grid")?;
    let hash = crate::arena::combat::grid_position_key(grid);
    let mount = room.target_block_center(owner, hash).ok_or("weapon_pose")?;
    let shot = LauncherShot::new(
        gun.block_type, weapon_type, hash, mount, 0, position, normalized, skin_type, None,
    );
    let guid = crate::world::next_entity_guid();
    let extra = shot.body_extra();
    let create = crate::arena_messages::create_emitter(&crate::arena_messages::EmitterCreate {
        guid,
        owner_id: intent.tank_guid,
        weapon_id: block,
        weapon_type,
        skin_type,
        action_type_id: config.emitter_action_id().ok_or("emitter_action")?.as_bytes(),
        combat_type: -1,
        pos: position,
        rot: rotation,
        extra_args: &extra,
    });
    let create = create.map_err(|_| "emitter_frame")?;
    let visual = MunitionVisual {
        grenade: Some(shot),
        guid,
        rotation,
        frame_cnt,
        sync_phase: 0,
        sent_rest: false,
        skin_type,
    };
    let team = munition_team(room, intent.tank_guid);
    let spec = fire_munition(
        &mut room.munitions,
        catalog,
        config,
        intent,
        block,
        weapon_type,
        team,
        position,
        direction,
        Some(visual),
    )?;
    room.munitions.grenade_starts.insert(guid, create);
    let frames = shot.muzzle_action(catalog, config, owner, block).into_iter().collect();
    Ok((spec, Some(frames)))
}

pub(crate) enum EmitterStart {
    Immediate(Vec<u8>, Vec<u8>),
    FirstStep,
}

/// Start a player's accepted shot in the same room-owned world as bot shots.
/// The caller provides the selected, validated 3040 barrel and the equipped
/// weapon selected by the 3041 handler. No client hit report creates a shot.
pub(crate) fn fire_player_munition(
    munitions: &mut RoomMunitions,
    catalog: &CombatCatalog,
    weapon: &crate::arena::combat::EquippedWeapon,
    owner: u64,
    team: Option<u8>,
    position: [f32; 3],
    direction: [f32; 3],
    visual: Option<PlayerEmitterVisual<'_>>,
) -> Result<Option<EmitterStart>, &'static str> {
    let aim = std::array::from_fn::<_, 3, _>(|axis| position[axis] + direction[axis]);
    let intent = BotFireIntent {
        shot_id: crate::bot_ai::ShotId(0),
        tank_guid: owner,
        block_guid: weapon.block_guid,
        target_guid: 0,
        aim_point: crate::bot_ai::Vec3::new(aim[0], aim[1], aim[2]),
    };
    let rotation = player_emitter_rotation(direction);
    let engine_visual = visual.map(|visual| MunitionVisual {
        grenade: visual.shot,
        guid: crate::world::next_entity_guid(),
        rotation,
        frame_cnt: visual.frame_cnt,
        sync_phase: 0,
        sent_rest: false,
        skin_type: visual.skin_type,
    });
    let visual_guid = engine_visual.map(|visual| visual.guid);
    let spec = fire_munition(
        munitions,
        catalog,
        &weapon.config,
        intent,
        weapon.block_guid,
        weapon.weapon_type_id,
        munition_team_key(owner, team),
        position,
        direction,
        engine_visual,
    )?;
    let (Some(visual), Some(guid)) = (visual, visual_guid) else {
        return Ok(None);
    };
    let extra = visual.shot.map_or_else(
        || player_emitter_extra(visual.button_aggregate),
        |shot| shot.body_extra(),
    );
    let create = crate::arena_messages::create_emitter(&crate::arena_messages::EmitterCreate {
        guid,
        owner_id: owner,
        weapon_id: weapon.block_guid,
        weapon_type: weapon.weapon_type_id,
        skin_type: visual.skin_type,
        action_type_id: visual.action_id,
        combat_type: -1,
        pos: position,
        rot: rotation,
        extra_args: &extra,
    })
    .expect("the validated emitter action and bounded extra args fit the frame");
    if weapon.config.is_bomb_projector() {
        // In 231 recorded shots the first pose was already 1–3 steps past
        // the muzzle. Do not send a zero-step pose or predict through a wall.
        munitions.grenade_starts.insert(guid, create);
        return Ok(Some(EmitterStart::FirstStep));
    }
    let pose = ClientSnapshot {
        frame_cnt: visual.frame_cnt,
        pos: position,
        rotation,
        velocity: direction.map(|value| value * spec.speed),
        angular_velocity: [0.0; 3],
        grounded: 0,
        in_contact: 0,
    };
    Ok(Some(EmitterStart::Immediate(
        create,
        crate::arena_messages::physics_full(guid, &pose),
    )))
}

fn fire_munition(
    munitions: &mut RoomMunitions,
    catalog: &CombatCatalog,
    config: &SkillConfig,
    intent: BotFireIntent,
    block: u64,
    weapon_type: u32,
    team: u32,
    position: [f32; 3],
    direction: [f32; 3],
    visual: Option<MunitionVisual>,
) -> Result<MunitionSpec, &'static str> {
    let spec = munition_spec(catalog, config)?;
    let owner = intent.tank_guid;
    let origin = MunitionOrigin {
        owner,
        team,
        weapon: u64::from(weapon_type),
        block,
    };
    let world = munitions.owners.entry(owner).or_default();
    let engine = world.engine.get_or_insert_with(|| {
        MunitionEngine::new(crate::arena::BOT_TICK_SECONDS).expect("fixed tick is positive")
    });
    let (id, _) = engine
        .fire(origin, spec, position, direction, None)
        .map_err(|_| "engine")?;
    let action = catalog
        .emitter_action_id_for(config)
        .and_then(|emitter| catalog.emitter_hit_action_id(emitter, weapon_type))
        .unwrap_or_else(|| format!("damage_{weapon_type}_0"));
    let grenade_blast = catalog.grenade_blast(action.as_bytes());
    let damage = shell_damage(&spec);
    let damage_profile = catalog.weapon_damage(weapon_type);
    world.shells.insert(
        id,
        MunitionShell {
            muzzle: position,
            // Keep the release tier on this body, not on the owner, who
            // may have started charging the next arrow before impact.
            emitter_tier: config.emitter_action_id()
                .and_then(|id| id.strip_prefix("emit_5104010_"))
                .and_then(|tier| tier.parse().ok()),
            intent,
            weapon_type,
            damage,
            core_damage: damage_profile.map_or(damage, |profile| profile.damage_vs_core),
            shield_damage: catalog.shield_damage(weapon_type)
                .or_else(|| damage_profile.and_then(|profile| profile.damage_vs_shield)),
            kind: spec.kind,
            blast_radius: spec.blast_radius,
            grenade_blast,
            block,
            visual,
        },
    );
    Ok(spec)
}

/// Team key for the munition scene. Unknown membership stays distinct from
/// every other tank so friendly-fire filtering matches the legacy path, which
/// only skipped a target when both teams were known and equal.
fn munition_team(room: &ArenaRoom, guid: u64) -> u32 {
    munition_team_key(guid, room.combat_teams.get(&guid).copied())
}

/// Game406 describes the replicated emitter from the recipient's viewpoint.
/// It is independent of whether the current mode permits hull damage.
pub(crate) fn sync_emitter_relations(
    room: &ArenaRoom,
    recipient: u64,
    frames: &mut Vec<Vec<u8>>,
) {
    for index in (0..frames.len()).rev() {
        let frame = &frames[index];
        let Some((1042, offset)) = crate::wire::decode_message_id(frame) else { continue };
        // The prefix of our own create_emitter encoder is three entity IDs
        // followed by the weapon type. Keep unobserved families unchanged.
        let body = &frame[offset..];
        let (guid, n) = crate::fields::read_u64(body).expect("emitter id");
        let (owner, m) = crate::fields::read_u64(&body[n..]).expect("emitter owner");
        let (_, k) = crate::fields::read_u64(&body[n + m..]).expect("emitter weapon");
        let (weapon, _) = crate::fields::read_u32(&body[n + m + k..]).expect("emitter type");
        if matches!(weapon,
            4100 | 4101 | 4_004_102 | 1_004_100 | 5_004_100 | 5_004_101
            | 1021 | 4090 | 6010 | 12030 | 2_013_010 | 3_204_010 | 3_404_010 | 3_511_020
        ) {
            let hostile = owner != recipient && munition_team(room, owner) != munition_team(room, recipient);
            frames.insert(index + 1, crate::arena_messages::sync_hostile_summon(guid, hostile));
        }
    }
}

fn munition_team_key(guid: u64, team: Option<u8>) -> u32 {
    team.map(u32::from).unwrap_or(u32::MAX - (guid as u32))
}

/// Nearest live enemy tank centre for a bomb drone, within the recovered
/// `max_distance`. The collider list already filters dead, dismantled and
/// non-combat tanks.
fn nearest_bomb_drone_target(
    tanks: &[TankColliders],
    owner: u64,
    team: u32,
    point: [f32; 3],
    max_distance: f32,
) -> Option<[f32; 3]> {
    let limit = if max_distance > 0.0 {
        max_distance * max_distance
    } else {
        f32::INFINITY
    };
    tanks
        .iter()
        .filter(|tank| tank.player != owner && tank.team != team)
        .map(|tank| {
            let distance = (0..3)
                .map(|axis| {
                    let delta = tank.position[axis] - point[axis];
                    delta * delta
                })
                .sum::<f32>();
            (distance, tank.position)
        })
        .filter(|(distance, _)| *distance <= limit)
        .min_by(|(left, _), (right, _)| left.total_cmp(right))
        .map(|(_, position)| position)
}

/// World-space tank colliders for the engine, carrying the same grid-key block
/// identity the hit settlement already uses.
pub(crate) fn munition_tanks(room: &ArenaRoom) -> Vec<TankColliders> {
    let alive = |guid: u64| {
        room.infinite
            .as_ref()
            .and_then(|rules| rules.competitor(guid))
            .is_none_or(|entry| entry.alive)
    };
    let mut out = Vec::new();
    let mut push = |guid: u64,
                    eligible: bool,
                    snapshot: ClientSnapshot,
                    health: &BTreeMap<u32, BlockHealth>| {
        if !eligible {
            return;
        }
        let blocks: Vec<(u64, [f32; 3], [f32; 3])> = health
            .iter()
            .filter(|(_, block)| block.hp > 0)
            .map(|(key, _)| {
                let grid = decode_grid_position_key(*key);
                (
                    u64::from(*key),
                    [
                        f32::from(grid[0]) * BLOCK_SIZE,
                        f32::from(grid[1]) * BLOCK_SIZE,
                        f32::from(grid[2]) * BLOCK_SIZE,
                    ],
                    [BLOCK_SIZE * 0.5; 3],
                )
            })
            .collect();
        if blocks.is_empty() {
            return;
        }
        out.push(TankColliders::from_local(
            guid,
            munition_team(room, guid),
            snapshot.pos,
            snapshot.rotation,
            &blocks,
        ));
    };
    for member in room.members.values() {
        let guid = member.player.id.get() as u64;
        let eligible = member.entered
            && !member.dismantled
            && member.participation == Participation::Combat
            && alive(guid)
            && room.combat_alive.get(&guid) != Some(&false);
        push(guid, eligible, member.snapshot, &member.health);
    }
    for guid in room.bots.guids() {
        let (Some(actor), Some(health)) = (room.bots.actor(guid), room.bots.health(guid)) else {
            continue;
        };
        let eligible =
            actor.is_alive() && alive(guid) && room.combat_alive.get(&guid) != Some(&false);
        push(guid, eligible, actor.snapshot(), health);
    }
    out
}

pub(crate) fn advance_munitions_with_controlled_vehicles(
    room: &mut ArenaRoom,
    geometry: &crate::arena_geometry::ArenaGeometry,
    controlled: Vec<TankColliders>,
    mut construction: Option<(&CombatCatalog, &mut crate::arena_skills::PlacedSkills)>,
) -> Vec<(BotShellHit, Option<(u64, u32)>)> {
    tracker::advance(room);
    mortar::advance(room);
    if room.munitions.owners.is_empty() {
        return Vec::new();
    }
    let Some(mesh) = room.munitions.ensure_mesh(geometry) else {
        return Vec::new();
    };
    let tanks = Arc::new(munition_tanks(room));
    let collision_tanks = if controlled.is_empty() {
        Arc::clone(&tanks)
    } else {
        Arc::new(tanks.iter().cloned().chain(controlled).collect())
    };
    let mut collision = projectile_scene::ProjectileWorld::new(room, geometry, &collision_tanks);
    collision.cells = grenade::projectile_cells(room, construction.as_ref().map(|(_, p)| &**p));
    let mut events = Vec::new();
    let mut observer_frames = Vec::new();
    let mut starts = std::mem::take(&mut room.munitions.grenade_starts);
    for (owner, world) in room.munitions.owners.iter_mut() {
        let Some(engine) = world.engine.as_mut() else {
            continue;
        };
        engine.guide_bomb_drones(|origin, point, range| {
            nearest_bomb_drone_target(tanks.as_slice(), origin.owner, origin.team, point, range)
        });
        let mut scene = MunitionScene::from_shared(Arc::clone(&mesh));
        scene.set_shared_tanks(Arc::clone(&collision_tanks));
        scene.ignore_player(Some(*owner));
        let scene = collision.for_owner(scene, *owner);
        for event in engine.step(&scene) {
            events.push((*owner, event));
        }
        for snapshot in engine.snapshots() {
            let Some(shell) = world.shells.get_mut(&snapshot.id) else {
                continue;
            };
            let is_tracker = tracker::is_tracker_weapon(shell.weapon_type);
            // A collision removes the engine body before its snapshot is
            // produced. Arm the next fixed step from the last live snapshot.
            if shell.weapon_type == 4070
                && snapshot.age + crate::arena::BOT_TICK_SECONDS >= mortar::FULL_EFFECT_TIME
            {
                shell.blast_radius = mortar::FULL_RADIUS;
            }
            let Some(visual) = shell.visual.as_mut() else {
                continue;
            };
            visual.frame_cnt = visual.frame_cnt.wrapping_add(1);
            let grenade = snapshot.kind == MunitionKind::Grenade;
            let interval = if grenade { 6 } else if is_tracker { 1 } else { 3 };
            let start = starts.remove(&visual.guid);
            // Keep one phase across band changes. After the first pose the
            // next mid-range update is step 4, and the next distant one step 7.
            visual.sync_phase = if start.is_some() { 0 } else { (visual.sync_phase + 1) % interval };
            if grenade || visual.sync_phase == 0 {
                let at_rest = grenade
                    && snapshot.velocity == [0.0; 3] && snapshot.angular_velocity == [0.0; 3];
                if at_rest && visual.sent_rest {
                    continue;
                }
                visual.sent_rest = at_rest;
                if is_tracker {
                    let speed = snapshot.velocity.iter().map(|v| v * v).sum::<f32>().sqrt();
                    if speed.is_finite() && speed > 0.0 {
                        visual.rotation =
                            player_emitter_rotation(snapshot.velocity.map(|v| v / speed));
                    }
                }
                let (rotation, angular_velocity) =
                    if grenade {
                        (snapshot.rotation, snapshot.angular_velocity)
                    } else {
                        (visual.rotation, [0.0; 3])
                    };
                let pose = ClientSnapshot {
                    frame_cnt: visual.frame_cnt,
                    pos: snapshot.position,
                    rotation,
                    velocity: snapshot.velocity,
                    angular_velocity,
                    grounded: 0,
                    in_contact: 0,
                };
                if let Some(create) = start {
                    observer_frames.push((0, create));
                    observer_frames.push((0, crate::arena_messages::physics_full(visual.guid, &pose)));
                } else if grenade {
                    room.munitions.grenade_poses.push(GrenadePose {
                        guid: visual.guid,
                        pose,
                        phase: visual.sync_phase,
                        stopped: at_rest,
                    });
                } else {
                    observer_frames.push((
                        lifecycle_recipient(*owner, shell.weapon_type),
                        crate::arena_messages::physics_interval(visual.guid, &pose, interval),
                    ));
                }
            }
        }
    }
    // A body that hit or left the scene in step one has no snapshot. Its
    // effects and removal still refer to the emitter created for that shot.
    observer_frames.extend(starts.into_values().map(|create| (0, create)));
    let mut complete = Vec::new();
    let mut frames = Vec::new();
    for (owner, event) in events {
        match event {
            MunitionEvent::Collision {
                id,
                point,
                center,
                first_contact,
                first_target,
                normal,
                target,
                ..
            } => {
                let Some(shell) = take_shell(&mut room.munitions, owner, id) else {
                    continue;
                };
                let building = target.filter(|hit| hit.player == 0).map(|hit| hit.block);
                if let Some(guid) = building
                    && let Some((catalog, placed)) = construction.as_mut()
                {
                    grenade::damage_direct_cell(
                        room, placed, catalog, &shell, guid, &mut observer_frames,
                    );
                }
                // Never interpret a placement GUID as a tank block hash.
                let target = target.filter(|hit| hit.player != 0);
                let exposed = |guid, hash| room.block_type_of(guid, hash)
                    .is_some_and(|kind| room.generator_exposed(guid, hash, kind));
                let generator_hull = target.is_some_and(|hit| exposed(hit.player, hit.block as u32));
                let direct_hit = || {
                    let mut hit = shell.hit(point);
                    hit.generator_hull = generator_hull;
                    hit
                };
                if tracker::is_tracker_weapon(shell.weapon_type) {
                    if let Some(visual) = shell.visual {
                        for body in
                            tracker::impact_actions(owner, &shell, visual, point, normal, target)
                                .expect("the bounded tracker impact actions fit the frame")
                        {
                            observer_frames.push((0, body));
                        }
                    }
                    queue_emitter_delete(
                        owner,
                        &shell,
                        EmitterDestroyReason::Hit,
                        &mut observer_frames,
                    );
                    if let Some(target) = target {
                        complete
                            .push((direct_hit(), Some((target.player, target.block as u32))));
                    }
                    continue;
                }
                if shell.weapon_type == 4070 && shell.blast_radius > 0.0 {
                    let direct = target.map(|hit| (hit.player, hit.block as u32));
                    let shield = |kind| crate::arena::combat::is_shield_block(kind)
                        || crate::arena::combat::is_ult_shield_block(kind);
                    if let Some((guid, hash)) = direct
                        && !generator_hull
                        && room.block_type_of(guid, hash).is_some_and(shield)
                    {
                        complete.push((shell.hit(point), direct));
                        continue;
                    }
                    let before = complete.len();
                    if direct.is_some() {
                        complete.push((direct_hit(), direct));
                    }
                    // Reuse the private linear falloff until per-block mortar
                    // HP samples are available. Never debit a direct hit twice.
                    let blast = crate::arena::combat::GrenadeBlast { radius: shell.blast_radius };
                    for hit in grenade_targets(room, owner, point, blast.radius, direct) {
                        let generator = exposed(hit.target, hit.block_hash);
                        if !generator && room.block_type_of(hit.target, hit.block_hash).is_some_and(shield) {
                            continue;
                        }
                        let damage = blast.damage_at(shell.damage, hit.distance);
                        if damage > 0 {
                            let mut radial = shell.blast_hit(point, damage);
                            radial.generator_hull = generator;
                            complete.push((radial, Some((hit.target, hit.block_hash))));
                        }
                    }
                    if complete.len() == before {
                        complete.push((shell.hit(point), None));
                    }
                    continue;
                }
                if let Some(visual) = shell.visual
                    && let Some(shot) = visual.grenade
                {
                    let key = target.map(|target| (target.player, target.block as u32))
                        .or_else(|| building.map(|guid| (guid, 0)));
                    for body in shot.impact(
                        room, owner, shell.block, visual.guid, key, center,
                        first_contact.unwrap_or(point), normal, first_target,
                    ) {
                        observer_frames.push((0, body));
                    }
                }
                if shell.kind == MunitionKind::BombDrone
                    && let Ok(frame) = encode_bomb_drone_explode(shell.block, point)
                {
                    frames.push(frame);
                }
                let reason = if shell.kind == MunitionKind::Grenade
                    && target.is_none() && first_contact.is_none()
                {
                    EmitterDestroyReason::SelfBomb
                } else {
                    EmitterDestroyReason::Hit
                };
                if !collision.cells.is_empty()
                    && let Some((catalog, placed)) = construction.as_mut()
                    && (generator_hull || !target.is_some_and(|hit| room.block_type_of(hit.player, hit.block as u32)
                        .is_some_and(|kind| crate::arena::combat::is_shield_block(kind)
                            || crate::arena::combat::is_ult_shield_block(kind))))
                {
                    grenade::damage_cells(
                        room, &shell, center, &collision.cells, catalog, placed, &mut observer_frames,
                    );
                }
                queue_emitter_delete(owner, &shell, reason, &mut observer_frames);
                if shell.weapon_type == 3_204_010 {
                    if let Some(hit) = target {
                        complete.push((direct_hit(), Some((hit.player, hit.block as u32))));
                    }
                    grenade::glow_overlap(room, &shell, point, center, target, &mut complete);
                    continue;
                }
                // emit_5004100 only runs overlap_5004100 on a body hit.
                // Preserve the contact for effects above and for shield
                // interception, but never charge a second direct hit on hull.
                let target = target.filter(|hit| {
                    shell.weapon_type != 5_004_100
                        || !generator_hull && room.block_type_of(hit.player, hit.block as u32).is_some_and(|kind| {
                            crate::arena::combat::is_shield_block(kind)
                                || crate::arena::combat::is_ult_shield_block(kind)
                        })
                });
                match target {
                    Some(target) if shell.damage == 0 => {
                        // The bow's shield column is independent of hull HP.
                        // Never queue a zero-damage 301 for ordinary blocks.
                        let key = (target.player, target.block as u32);
                        if !generator_hull && player_projectile_without_damage_value(shell.weapon_type)
                            && room.block_type_of(key.0, key.1)
                                .is_some_and(crate::arena::combat::is_shield_block)
                        {
                            complete.push((shell.hit(point), Some(key)));
                        }
                    }
                    Some(target) => {
                        complete.push((direct_hit(), Some((target.player, target.block as u32))));
                    }
                    None => {
                        // Ground, wall and overlap-only contacts all use the
                        // actual blast centre from the physics step.
                        let mut settled = false;
                        if let Some(blast) = shell.grenade_blast {
                            for hit in grenade_targets(room, owner, point, blast.radius, None) {
                                let Some(block_type) = room.block_type_of(hit.target, hit.block_hash)
                                else {
                                    continue;
                                };
                                let exposed = room.generator_exposed(hit.target, hit.block_hash, block_type);
                                let base = if !exposed && crate::arena::combat::is_shield_block(block_type) {
                                    let Some(damage) = shell.shield_damage else { continue };
                                    damage
                                } else if crate::arena::combat::is_core(block_type) {
                                    shell.core_damage
                                } else {
                                    shell.damage
                                };
                                let damage = blast.damage_at(base, hit.distance);
                                if damage == 0 {
                                    continue;
                                }
                                let mut radial = shell.blast_hit(point, damage);
                                radial.generator_hull = exposed;
                                complete.push((radial, Some((hit.target, hit.block_hash))));
                                settled = true;
                            }
                        } else if shell.blast_radius > 0.0 {
                            for hit in grenade_targets(room, owner, point, shell.blast_radius, None)
                            {
                                complete
                                    .push((shell.hit(point), Some((hit.target, hit.block_hash))));
                                settled = true;
                            }
                        }
                        if !settled {
                            complete.push((shell.hit(point), None));
                        }
                    }
                }
            }
            MunitionEvent::Exploded {
                id,
                point,
                blast_radius,
                ..
            } => {
                let Some(shell) = take_shell(&mut room.munitions, owner, id) else {
                    continue;
                };
                queue_emitter_delete(
                    owner,
                    &shell,
                    EmitterDestroyReason::SelfBomb,
                    &mut observer_frames,
                );
                match shell.kind {
                    MunitionKind::Mine => {
                        if let Ok(frame) = encode_mine_explode(shell.block) {
                            frames.push(frame);
                        }
                    }
                    MunitionKind::BombDrone => {
                        if let Ok(frame) = encode_bomb_drone_explode(shell.block, point) {
                            frames.push(frame);
                        }
                    }
                    _ => {}
                }
                if blast_radius <= 0.0 {
                    continue;
                }
                for hit in grenade_targets(room, owner, point, blast_radius, None) {
                    complete.push((shell.hit(point), Some((hit.target, hit.block_hash))));
                }
            }
            MunitionEvent::OutOfRange { id, point, .. }
            | MunitionEvent::Expired { id, point, .. } => {
                if let Some(shell) = take_shell(&mut room.munitions, owner, id) {
                    queue_emitter_delete(
                        owner,
                        &shell,
                        EmitterDestroyReason::Removed,
                        &mut observer_frames,
                    );
                    if !tracker::is_tracker_weapon(shell.weapon_type) {
                        complete.push((shell.hit(point), None));
                    }
                }
            }
            MunitionEvent::Landed { id, .. } => {
                tracker::land(&mut room.munitions, owner, id, &mut observer_frames);
            }
            _ => {}
        }
    }
    room.munitions.frames.extend(frames);
    room.munitions.observer_frames.extend(observer_frames);
    room.munitions.owners.retain(|_, world| {
        world
            .engine
            .as_ref()
            .is_some_and(|engine| engine.live_count() > 0)
    });
    complete
}

fn queue_emitter_delete(
    owner: u64,
    shell: &MunitionShell,
    reason: EmitterDestroyReason,
    observer_frames: &mut Vec<(u64, Vec<u8>)>,
) {
    if let Some(visual) = shell.visual {
        observer_frames.push((
            lifecycle_recipient(owner, shell.weapon_type),
            crate::arena_messages::delete_emitter(visual.guid, shell.weapon_type, reason),
        ));
    }
}

/// Tracker, non-local mortar and player-authoritative projectile bodies are server-owned
/// for every peer, including the firing player. The official occupy-play
/// capture shows the firing device receiving its own 4100 `1042`, `108` pose
/// and `510` deletion frames after sending 3040/3041, with no s2c `1020`.
/// Other player-launched projectiles retain the native local owner copy and
/// suppress the mirrored lifecycle from the owner.
fn lifecycle_recipient(owner: u64, weapon_type: u32) -> u64 {
    if tracker::is_tracker_weapon(weapon_type)
        || mortar::is_mortar_weapon(weapon_type)
        || player_authoritative_projectile(weapon_type)
    {
        0
    } else {
        owner
    }
}

fn take_shell(
    munitions: &mut RoomMunitions,
    owner: u64,
    id: crate::munitions::MunitionId,
) -> Option<MunitionShell> {
    munitions.owners.get_mut(&owner)?.shells.remove(&id)
}

/// Game3030 launch facts. `weapon` is the reported `weapon_type`, `damage`
/// comes from the launcher block's recovered weapon row, `launcher` is the
/// block GUID that owns the projectile. The remaining fields are the native
/// spawn report verbatim: they are exactly what Game1037 `c_missile_fire`
/// hands to `bullet_missile.on_missile_fire` on every observer.
#[derive(Clone, Debug, PartialEq)]
pub struct MissileLaunch {
    pub weapon: u32,
    pub launcher: u64,
    pub damage: u16,
    pub pos: [f32; 3],
    pub rot: [f32; 4],
    pub action: Vec<u8>,
    pub action_obj: Vec<u8>,
}

/// First Game1031/3031 sample of one launch: the moment the client-generated
/// bullet id becomes known, so observers can create the missile entity.
#[derive(Clone, Debug, PartialEq)]
pub struct MissileStart {
    pub owner: u64,
    pub bullet_id: u64,
    pub launch: MissileLaunch,
    pub rot: [f32; 4],
}

/// One Game3032 explosion, already resolved to the flight sample that preceded
/// it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MissileBlast {
    pub owner: u64,
    pub weapon: u32,
    pub launcher: u64,
    pub damage: u16,
    pub position: [f32; 3],
}

#[derive(Clone, Debug, PartialEq)]
struct MissileTrack {
    owner: u64,
    weapon: u32,
    launcher: u64,
    damage: u16,
    pos: [f32; 3],
    rot: [f32; 4],
    action: Vec<u8>,
    action_obj: Vec<u8>,
}

#[derive(Default)]
pub struct VolleyLedger {
    next: u64,
    pending: BTreeMap<u64, Volley>,
    /// Game3030 launch that has not seen its first Game3031 yet, per owner.
    launches: BTreeMap<u64, MissileLaunch>,
    /// Game3031/3032 correlation keyed by the client-generated bullet id.
    missiles: BTreeMap<u64, MissileTrack>,
}

struct Volley {
    actor: u64,
    weapons: BTreeSet<u64>,
    targets: BTreeSet<u64>,
    consumed: BTreeSet<u64>,
    /// Server-side shot body issued with this volley, if any. Auto-gun shots
    /// get both a predicted body and a client witness; the ledger keeps the
    /// two from settling the same hit twice.
    shot: Option<u64>,
    /// True once one authority applied this shot's damage.
    shot_settled: bool,
}

impl VolleyLedger {
    pub fn issue(
        &mut self,
        actor: u64,
        weapons: BTreeSet<u64>,
        targets: BTreeSet<u64>,
        shot: Option<u64>,
    ) -> u64 {
        self.next = self
            .next
            .checked_add(1)
            .expect("room volley serial exhausted");
        self.pending.insert(
            self.next,
            Volley {
                actor,
                weapons,
                targets,
                consumed: BTreeSet::new(),
                shot,
                shot_settled: false,
            },
        );
        if self.pending.len() > RETAINED_VOLLEYS {
            self.pending.pop_first();
        }
        self.next
    }

    pub fn accepts(&self, serial: u64, actor: u64, weapon: u64, target: u64) -> bool {
        self.pending.get(&serial).is_some_and(|volley| {
            volley.actor == actor
                && volley.weapons.contains(&weapon)
                && volley.targets.contains(&target)
                && !volley.consumed.contains(&weapon)
                && !volley.shot_settled
        })
    }

    // Called only after a validated target block actually lost HP.
    pub fn consume(&mut self, serial: u64, weapon: u64) {
        if let Some(volley) = self.pending.get_mut(&serial) {
            volley.consumed.insert(weapon);
            volley.shot_settled = true;
        }
    }

    /// The server body for `actor`'s `shot` applied its damage; a later
    /// witness for the same shot is a replay. Shot ids are per robot, so the
    /// actor is part of the key.
    pub fn settle_shot(&mut self, actor: u64, shot: u64) {
        for volley in self.pending.values_mut() {
            if volley.actor == actor && volley.shot == Some(shot) {
                volley.shot_settled = true;
            }
        }
    }

    /// True when this shot was already settled by a witness or its body.
    pub fn shot_settled(&self, actor: u64, shot: u64) -> bool {
        self.pending
            .values()
            .any(|volley| volley.actor == actor && volley.shot == Some(shot) && volley.shot_settled)
    }

    // New life or departure cannot inherit any pending old-life hit.
    pub fn invalidate_life(&mut self, guid: u64) {
        self.pending.retain(|_, volley| {
            volley.targets.remove(&guid);
            volley.actor != guid
        });
        self.launches.remove(&guid);
        self.missiles.retain(|_, missile| missile.owner != guid);
    }

    /// Game3030: remember where this owner's missile left the launcher. The
    /// body has no bullet id, so it stays pending until the first Game3031.
    pub fn launch_missile(&mut self, owner: u64, launch: MissileLaunch) {
        self.launches.insert(owner, launch);
    }

    /// Game3031: bind the owner's pending launch to the bullet id the client
    /// uses and remember the newest flight sample. The first binding returns
    /// the launch facts so the caller can announce Game1037 to observers.
    pub fn track_missile(
        &mut self,
        owner: u64,
        bullet_id: u64,
        pos: [f32; 3],
        rot: [f32; 4],
    ) -> Option<MissileStart> {
        if let Some(track) = self.missiles.get_mut(&bullet_id) {
            if track.owner == owner {
                track.pos = pos;
                track.rot = rot;
            }
            return None;
        }
        let launch = self.launches.remove(&owner)?;
        let start = MissileStart {
            owner,
            bullet_id,
            rot,
            launch: MissileLaunch {
                pos,
                ..launch.clone()
            },
        };
        self.missiles.insert(
            bullet_id,
            MissileTrack {
                owner,
                weapon: launch.weapon,
                launcher: launch.launcher,
                damage: launch.damage,
                pos,
                rot,
                action: launch.action,
                action_obj: launch.action_obj,
            },
        );
        if self.missiles.len() > RETAINED_MISSILES {
            self.missiles.pop_first();
        }
        Some(start)
    }

    /// Retire only the bound missile. An unrelated or late Game3032 must leave
    /// the owner's next pending Game3030 intact.
    pub fn explode_missile(&mut self, owner: u64, bullet_id: u64) -> Option<MissileBlast> {
        if self.missiles.get(&bullet_id)?.owner != owner {
            return None;
        }
        let track = self.missiles.remove(&bullet_id)?;
        Some(MissileBlast {
            owner,
            weapon: track.weapon,
            launcher: track.launcher,
            damage: track.damage,
            position: track.pos,
        })
    }
}

pub fn marker(
    actor: u64,
    target: u64,
    target_block: u64,
    shield: u64,
    serial: u64,
    weapons: &BTreeSet<u64>,
) -> Result<Vec<u8>, crate::fields::FieldError> {
    let extra = rmpv::Value::Map(vec![
        ("serial".into(), serial.into()),
        (
            "weapons".into(),
            rmpv::Value::Array(weapons.iter().copied().map(Into::into).collect()),
        ),
        ("target_block".into(), target_block.into()),
        ("shield".into(), shield.into()),
    ]);
    let mut packed = Vec::new();
    rmpv::encode::write_value(&mut packed, &extra).expect("writing MsgPack to Vec cannot fail");
    let mut out = crate::wire::encode_message_id(1038).expect("native message ID");
    out.extend(crate::fields::encode_string(MARKER)?);
    for value in [actor, 0, 0, target] {
        out.extend(crate::fields::encode_u64(value));
    }
    out.extend(crate::fields::encode_u32(0));
    out.extend(crate::fields::encode_bytes(&packed)?);
    out.extend(crate::fields::encode_bytes(&[0x80])?);
    Ok(out)
}

pub fn serial_from_extra(bytes: &[u8]) -> Option<u64> {
    let value = crate::arena::combat::unpack_message(bytes).ok()?;
    value
        .as_map()?
        .iter()
        .find(|(key, _)| key.as_str() == Some(EXTRA_KEY))?
        .1
        .as_u64()
}

/// One tank the blast reaches, with the block nearest the explosion point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlastHit {
    pub target: u64,
    pub block_hash: u32,
    pub distance: f32,
}

pub(crate) fn quaternion_rotate(rotation: [f32; 4], value: [f32; 3]) -> [f32; 3] {
    let norm = rotation.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm <= f32::EPSILON {
        return value;
    }
    let w = rotation[3] / norm;
    let axis = [rotation[0] / norm, rotation[1] / norm, rotation[2] / norm];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let t = cross(axis, value).map(|v| 2.0 * v);
    let tx = cross(axis, t);
    [
        value[0] + w * t[0] + tx[0],
        value[1] + w * t[1] + tx[1],
        value[2] + w * t[2] + tx[2],
    ]
}

/// World position of one native grid block under the tank's reported pose.
/// The same grid/scale/rotation rule as the missile envelope above.
pub fn block_world_position(snapshot: ClientSnapshot, block_hash: u32) -> [f32; 3] {
    let grid = decode_grid_position_key(block_hash);
    let local = [
        f32::from(grid[0]) * BLOCK_SIZE,
        f32::from(grid[1]) * BLOCK_SIZE,
        f32::from(grid[2]) * BLOCK_SIZE,
    ];
    local_world_position(snapshot, local)
}

pub(crate) fn local_world_position(snapshot: ClientSnapshot, local: [f32; 3]) -> [f32; 3] {
    let rotated = quaternion_rotate(snapshot.rotation, local);
    [
        rotated[0] + snapshot.pos[0],
        rotated[1] + snapshot.pos[1],
        rotated[2] + snapshot.pos[2],
    ]
}

fn block_distance(
    snapshot: ClientSnapshot,
    block_hash: u32,
    point: [f32; 3],
    rotary: Option<&crate::identity::identity_rotary::RotaryVehicle>,
) -> f32 {
    let world = rotary.and_then(|state| state.block_world_position(snapshot, block_hash))
        .unwrap_or_else(|| block_world_position(snapshot, block_hash));
    ((world[0] - point[0]).powi(2) + (world[1] - point[1]).powi(2) + (world[2] - point[2]).powi(2))
        .sqrt()
}

/// Every live enemy block inside one recovered bomb-projector envelope. The
/// caller excludes the block already settled by the direct Game3020 hit, so a
/// shot never damages one module twice. Membership has no recovered team id;
/// apart from the firing tank itself, every live combatant is treated as an
/// enemy (the arena family is free-for-all).
pub fn grenade_targets(
    room: &ArenaRoom,
    owner: u64,
    position: [f32; 3],
    radius: f32,
    exclude: Option<(u64, u32)>,
) -> Vec<BlastHit> {
    let alive = |guid: u64| {
        room.infinite
            .as_ref()
            .and_then(|rules| rules.competitor(guid))
            .is_none_or(|entry| entry.alive)
    };
    let mut hits = Vec::new();
    let mut seen = BTreeSet::new();
    for (ticket, member) in &room.members {
        let guid = member.player.id.get() as u64;
        if !member.entered
            || member.participation != Participation::Combat
            || member.dismantled
            || guid == owner
            || room.combat_alive.get(&guid) == Some(&false)
            || room
                .combat_teams
                .get(&guid)
                .zip(room.combat_teams.get(&owner))
                .is_some_and(|(a, b)| a == b)
            || !alive(guid)
        {
            continue;
        }
        for (block_hash, block) in &member.health {
            if block.hp == 0 || exclude == Some((guid, *block_hash)) {
                continue;
            }
            let distance = block_distance(member.snapshot, *block_hash, position, room.rotary.get(ticket));
            if distance.is_finite() && distance <= radius && seen.insert((guid, *block_hash)) {
                hits.push(BlastHit {
                    target: guid,
                    block_hash: *block_hash,
                    distance,
                });
            }
        }
    }
    for guid in room.bots.guids() {
        if guid == owner
            || !alive(guid)
            || room.combat_alive.get(&guid) == Some(&false)
            || room
                .combat_teams
                .get(&guid)
                .zip(room.combat_teams.get(&owner))
                .is_some_and(|(a, b)| a == b)
        {
            continue;
        }
        let Some(actor) = room.bots.actor(guid) else {
            continue;
        };
        if !actor.is_alive() {
            continue;
        }
        let Some(health) = room.bots.health(guid) else {
            continue;
        };
        let snapshot = actor.snapshot();
        for (block_hash, block) in health {
            if block.hp == 0 || exclude == Some((guid, *block_hash)) {
                continue;
            }
            let distance = block_distance(snapshot, *block_hash, position, None);
            if distance.is_finite() && distance <= radius && seen.insert((guid, *block_hash)) {
                hits.push(BlastHit {
                    target: guid,
                    block_hash: *block_hash,
                    distance,
                });
            }
        }
    }
    hits
}

pub(crate) fn resolve_missile_hits(
    room: &mut ArenaRoom,
    blast: &MissileBlast,
    position: [f32; 3],
    hits: impl IntoIterator<Item = BlastHit>,
    catalog: &CombatCatalog,
    break_core: bool,
) -> Vec<HitOutcome> {
    // The recovered damage rows are numbered (`damage_4050_0`); a plain
    // `damage_<type>` string resolves neither the blast lookup nor the
    // client's `drop_impulse` debris row. Use the real action id.
    let action_type = catalog
        .damage_action_id(blast.weapon)
        .map(|id| id.as_bytes().to_vec())
        .unwrap_or_else(|| format!("damage_{}", blast.weapon).into_bytes());
    let mut outcomes = Vec::new();
    for hit in hits {
        let ticket = room
            .members
            .iter()
            .find(|(_, member)| member.player.id.get() as u64 == hit.target)
            .map(|(ticket, _)| *ticket);
        let outcome = match ticket {
            Some(ticket) => room.resolve_member_hit(
                ticket,
                hit.block_hash,
                blast.damage,
                &action_type,
                blast.owner,
                position,
                break_core,
                catalog,
            ),
            None => room.resolve_bot_hit_from(
                blast.owner,
                hit.target,
                hit.block_hash,
                blast.damage,
                &action_type,
                break_core,
                catalog,
            ),
        };
        if let Some(outcome) = outcome {
            outcomes.push(outcome);
        }
    }
    outcomes
}


