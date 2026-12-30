//! Capture-map pools and the private-server position table for 3v3 single-tower
//! rooms.
//!
//! Sources are the archived literal tables only:
//!
//! * `info_match.DATA[id].scene` names one preview/fallback scene.
//! * `info_match.DATA[id].rotate_scene` is the readable map pool. The
//!   custom-room row 602 rotates `[243, 244, 246, 140]` and the party row
//!   3013 rotates `[211, 213, 230, 140]`. Rows 600/604 carry no static
//!   `rotate_scene`; the user explicitly asks for multiple random maps there,
//!   so they use the same four venue groups `[211, 213, 230, 140]`. The solo
//!   rows 601/611 keep their single recovered scene 211.
//! * `info_scene.DATA[id]` supplies each scene's `entrance_pos`/`entrance_rot`
//!   and its display name.
//!
//! Scene anchors:
//!
//! Each venue's tower XZ is recovered from the capture-zone marker drawn on
//! its own minimap texture using that row's `info_scene.minimap.center_pos`
//! and `side_offset` (the marker is the white rook inside the dashed capture
//! square; the 140 airship marker is the reactor dome):
//! 211/243 `(-1596, 49)` equals `info_gameplay_3v3_occupy_area.CENTER_POS`,
//! 213/244 `(-801.63, -1164.015)` equals `robot_target_pos`,
//! 230/246 `(-1187.72, -313.85)` equals `robot_target_pos`,
//! 140 `(-340.28, -1199.45)` equals `robot_target_pos`,
//! 215 `(-1596, -330)` is the tutorial capture marker centre, not
//! `robot_target_pos` `(-1600, 35)` which is 365 units north of the marker.
//! The Y values are probe references, not final resting heights: exported
//! scene triangles supply the actual playable floor beneath every derived
//! tower, spawn, repair-kit and shield point.
//!
//! These are static scene rows, not recovered dynamic Game1336/1299/1333
//! captures. The global `info_gameplay_3v3_occupy_area.CENTER_POS` happens to
//! equal scene 211/243's minimap marker; the global
//! `info_gameplay_3v3_occupy_area.ROBOT_TARGET_POS` matches no venue marker
//! and is not used.
//!
//! Team pads and objects are private placements on connected navigation
//! surfaces. The station has a smaller connected island than the other venues.

use crate::arena_geometry::ArenaGeometry;
use getrandom::fill;

pub const CAPTURE_LANES: [f32; 3] = [-100.0, 0.0, 100.0];
const TEAM_HALF_Z: f32 = 190.0;
const REPAIR_KIT_X: f32 = 185.0;
const TOWER_RADIUS: f32 = 35.0;
/// Scenes 230/246 place the tower at the centre of a sealed structure. The
/// nearest walkable node connected to all six spawn seats is 72.54 units from
/// the tower, so 35 and 70 leave every spawn with no capture route; 75 is the
/// first five-unit navigation grid radius that includes that component.
const TOWER_RADIUS_PAGODA: f32 = 75.0;
const TOWER_VERTICAL_TOLERANCE: f32 = 75.0;
const KIT_REST_LIFT: f32 = 1.0;
const SHIELD_REST_LIFT: f32 = 1.0;
const PROBE_ABOVE_TOWER: f32 = 100.0;
const WALKABLE_NORMAL_Y: f32 = 0.5;

/// One playable capture venue instance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureMap {
    /// `info_scene` row / scene group id.
    pub scene: u16,
    /// Shared geometry: one bundle can be placed as several `info_scene` rows.
    pub bundle: &'static str,
    /// `info_scene.DATA[id].name`, kept for diagnostics.
    pub name: &'static str,
    pub entrance: [f32; 3],
    pub rotation: f32,
    /// Minimap marker with a probe height for the playable level.
    pub tower: [f32; 3],
    pub tower_radius: f32,
    pub vertical_tolerance: f32,
    pub repair_kits: [[f32; 3]; 2],
    pub blue_spawns: [[f32; 3]; 3],
    pub red_spawns: [[f32; 3]; 3],
    pub blue_shield: [f32; 3],
    pub red_shield: [f32; 3],
}

const VENUE_1: [f32; 3] = [-1596.0, -31.0, 49.0];
const VENUE_2: [f32; 3] = [-801.63, -252.65, -1164.015];
const VENUE_3: [f32; 3] = [-1187.72, 0.0, -313.85];
const VENUE_4: [f32; 3] = [-340.28, 4261.11, -1199.45];
const VENUE_5: [f32; 3] = [-1596.0, 0.0, -330.0];

const fn point(tower: [f32; 3], x: f32, z: f32) -> [f32; 3] {
    [tower[0] + x, tower[1], tower[2] + z]
}

// A row-90 hull is 70 units wide. Stagger the station wings to keep
// the three hulls apart without leaving the connected central platform.
const fn station_spawns(side: f32) -> [[f32; 3]; 3] {
    [
        point(VENUE_1, -75.0, side * 55.0),
        point(VENUE_1, 0.0, side * 95.0),
        point(VENUE_1, 75.0, side * 55.0),
    ]
}

const fn spawns(tower: [f32; 3], side: f32) -> [[f32; 3]; 3] {
    let z = side * TEAM_HALF_Z;
    [
        point(tower, CAPTURE_LANES[0], z),
        point(tower, CAPTURE_LANES[1], z),
        point(tower, CAPTURE_LANES[2], z),
    ]
}

const fn repair_kits(tower: [f32; 3], x: f32) -> [[f32; 3]; 2] {
    [point(tower, -x, 0.0), point(tower, x, 0.0)]
}

const MAPS: &[CaptureMap] = &[
    CaptureMap {
        scene: 211,
        bundle: "game_3v3control",
        name: "正式_占点模式_1号场景",
        entrance: [-1616.0, 84.0, 1016.0],
        rotation: 0.0,
        tower: VENUE_1,
        tower_radius: TOWER_RADIUS,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_1, 95.0),
        blue_spawns: station_spawns(-1.0),
        red_spawns: station_spawns(1.0),
        blue_shield: point(VENUE_1, 0.0, -45.0),
        red_shield: point(VENUE_1, 0.0, 45.0),
    },
    CaptureMap {
        scene: 243,
        bundle: "game_3v3control",
        name: "正式_自定义房间_占点模式场景",
        entrance: [-1619.0, 84.0, -3404.0],
        rotation: 0.0,
        tower: VENUE_1,
        tower_radius: TOWER_RADIUS,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_1, 95.0),
        blue_spawns: station_spawns(-1.0),
        red_spawns: station_spawns(1.0),
        blue_shield: point(VENUE_1, 0.0, -45.0),
        red_shield: point(VENUE_1, 0.0, 45.0),
    },
    CaptureMap {
        scene: 213,
        bundle: "game_3v3control_02",
        name: "正式_占点模式_2号场景",
        entrance: [-2220.0, 10.0, -1066.0],
        rotation: 0.0,
        tower: VENUE_2,
        tower_radius: TOWER_RADIUS,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_2, REPAIR_KIT_X),
        blue_spawns: spawns(VENUE_2, -1.0),
        red_spawns: spawns(VENUE_2, 1.0),
        blue_shield: point(VENUE_2, 0.0, -120.0),
        red_shield: point(VENUE_2, 0.0, 120.0),
    },
    CaptureMap {
        scene: 244,
        bundle: "game_3v3control_02",
        name: "正式_自定义房间_占点模式02场景",
        entrance: [3183.0, 50.0, 1314.0],
        rotation: 0.0,
        tower: VENUE_2,
        tower_radius: TOWER_RADIUS,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_2, REPAIR_KIT_X),
        blue_spawns: spawns(VENUE_2, -1.0),
        red_spawns: spawns(VENUE_2, 1.0),
        blue_shield: point(VENUE_2, 0.0, -120.0),
        red_shield: point(VENUE_2, 0.0, 120.0),
    },
    CaptureMap {
        scene: 215,
        bundle: "game_3v3control_simple",
        name: "正式_占点模式_教学",
        // info_scene stores y=145; the observed 603 playable tank centre is
        // y=85.343 above the y=66 ground.
        entrance: [-1615.0, 85.343, -3510.0],
        rotation: 0.0,
        tower: VENUE_5,
        tower_radius: TOWER_RADIUS,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_5, REPAIR_KIT_X),
        blue_spawns: spawns(VENUE_5, -1.0),
        red_spawns: spawns(VENUE_5, 1.0),
        blue_shield: point(VENUE_5, 0.0, -120.0),
        red_shield: point(VENUE_5, 0.0, 120.0),
    },
    CaptureMap {
        scene: 230,
        bundle: "game_3v3control_03",
        name: "正式_占点模式_3号场景",
        entrance: [-763.0, 150.0, -3200.0],
        rotation: 0.0,
        tower: VENUE_3,
        tower_radius: TOWER_RADIUS_PAGODA,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_3, REPAIR_KIT_X),
        blue_spawns: spawns(VENUE_3, -1.0),
        red_spawns: spawns(VENUE_3, 1.0),
        blue_shield: point(VENUE_3, 0.0, -120.0),
        red_shield: point(VENUE_3, 0.0, 120.0),
    },
    CaptureMap {
        scene: 246,
        bundle: "game_3v3control_03",
        name: "正式_自定义房间_占点3号场景",
        entrance: [-1426.0, 150.0, -4124.0],
        rotation: 0.0,
        tower: VENUE_3,
        tower_radius: TOWER_RADIUS_PAGODA,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_3, REPAIR_KIT_X),
        blue_spawns: spawns(VENUE_3, -1.0),
        red_spawns: spawns(VENUE_3, 1.0),
        blue_shield: point(VENUE_3, 0.0, -120.0),
        red_shield: point(VENUE_3, 0.0, 120.0),
    },
    CaptureMap {
        scene: 140,
        bundle: "airship_black",
        name: "正式_3v3占点战舰图",
        entrance: [-242.0, 4264.0, 448.0],
        rotation: 0.0,
        tower: VENUE_4,
        tower_radius: TOWER_RADIUS,
        vertical_tolerance: TOWER_VERTICAL_TOLERANCE,
        repair_kits: repair_kits(VENUE_4, REPAIR_KIT_X),
        blue_spawns: spawns(VENUE_4, -1.0),
        red_spawns: spawns(VENUE_4, 1.0),
        blue_shield: point(VENUE_4, 0.0, -120.0),
        red_shield: point(VENUE_4, 0.0, 120.0),
    },
];

impl CaptureMap {
    pub fn team_spawns(&self, red: bool) -> &[[f32; 3]; 3] {
        if red {
            &self.red_spawns
        } else {
            &self.blue_spawns
        }
    }

    pub fn spawn_pose(
        &self,
        red: bool,
        lane: usize,
        geometry: Option<&ArenaGeometry>,
    ) -> Option<([f32; 3], [f32; 4])> {
        let authored = *self.team_spawns(red).get(lane)?;
        let position = self.settled(authored, crate::world::TANK_REST_CLEARANCE, geometry);
        let rotation = if red {
            [0.0, 1.0, 0.0, 0.0]
        } else {
            [0.0, 0.0, 0.0, 1.0]
        };
        Some((position, rotation))
    }

    /// Tower model base at this scene's XZ. Exported scene triangles are the
    /// authority; without them the authored table value is the explicit
    /// fallback and the caller must report that the tower was not landed.
    pub fn tower_position(&self, geometry: Option<&ArenaGeometry>) -> [f32; 3] {
        self.settled(self.tower, 0.0, geometry)
    }

    /// Repair-kit entity centre on the sampled ground. `KIT_REST_LIFT` is the
    /// existing one-unit model rest offset, not an authored ground height.
    pub fn repair_kit_position(
        &self,
        index: usize,
        geometry: Option<&ArenaGeometry>,
    ) -> Option<[f32; 3]> {
        self.repair_kits
            .get(index)
            .copied()
            .map(|authored| self.settled(authored, KIT_REST_LIFT, geometry))
    }

    pub fn shield_pose(&self, red: bool, geometry: Option<&ArenaGeometry>) -> ([f32; 3], [f32; 4]) {
        let authored = if red {
            self.red_shield
        } else {
            self.blue_shield
        };
        let rotation = if red {
            [0.0, 1.0, 0.0, 0.0]
        } else {
            [0.0, 0.0, 0.0, 1.0]
        };
        (self.settled(authored, SHIELD_REST_LIFT, geometry), rotation)
    }

    fn settled(&self, authored: [f32; 3], lift: f32, geometry: Option<&ArenaGeometry>) -> [f32; 3] {
        let ground = geometry.and_then(|geometry| {
            geometry.upward_surface_under(
                [authored[0], self.tower[1] + PROBE_ABOVE_TOWER, authored[2]],
                WALKABLE_NORMAL_Y,
            )
        });
        ground.map_or(authored, |ground| [authored[0], ground + lift, authored[2]])
    }
}

/// Recovered `rotate_scene` pool for one match type. An empty slice means the
/// row has no readable pool and keeps `info_match.scene`.
pub fn pool(match_type: u16) -> &'static [u16] {
    match match_type {
        // No static rotate_scene on these rows; the user asks for the full
        // four-venue rotation, using the group aliases 211/213/230 plus the
        // original airship map 140.
        600 | 604 => &[211, 213, 230, 140],
        // Single-control solo rows keep their recovered scene 211.
        601 | 611 => &[211],
        // info_match rotate_scene = [243, 244, 246, 140].
        602 => &[243, 244, 246, 140],
        // Tutorial capture row; info_match[603].scene = 215.
        603 => &[215],
        // info_match rotate_scene = [211, 213, 230, 140].
        3013 => &[211, 213, 230, 140],
        _ => &[],
    }
}

pub fn map(scene: u16) -> Option<&'static CaptureMap> {
    MAPS.iter().find(|map| map.scene == scene)
}

/// Pick one pool entry for a brand-new room. `identity`/`arena` call this once
/// during room creation, so every member of the room shares the choice.
pub fn select(match_type: u16) -> Option<&'static CaptureMap> {
    let pool = pool(match_type);
    if pool.is_empty() {
        return None;
    }
    map(pool[random_index(pool.len())])
}

/// Tower anchor for a room whose settled spawn pose is `origin`.
///
/// The room's initial pose is the chosen scene's entrance, so a planar match
/// against the recovered entrances resolves which venue this room is on
/// without threading a new parameter through `identity.rs`.
pub fn tower_for_origin(origin: [f32; 3]) -> Option<[f32; 3]> {
    MAPS.iter()
        .find(|map| {
            (map.entrance[0] - origin[0]).abs() < 3.0 && (map.entrance[2] - origin[2]).abs() < 3.0
        })
        .map(|map| map.tower)
}

/// Per-round pool selection from the existing `getrandom` dependency.
fn random_index(len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let mut bytes = [0u8; 4];
    if fill(&mut bytes).is_err() {
        // A platform without an entropy source still has to choose a map;
        // the pool index only needs to be in range.
        return 0;
    }
    (u32::from_le_bytes(bytes) as usize) % len
}
