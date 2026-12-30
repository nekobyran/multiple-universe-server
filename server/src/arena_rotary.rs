//! Official private-server rotary extension. Grid coordinates and attachment
//! points reuse the editor graph; angles are radians and time is in seconds.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::attachment::{self, Node, Point};
use super::combat;
use crate::trial_messages::BlueprintData;

pub(crate) const ROTARY_CAPABILITY: &str = "astracraft.rotary";
pub(crate) const ROTARY_PROTOCOL: u32 = 1;
pub(crate) const ROTARY_AXIS: u32 = 61001;
pub(crate) const ROTARY_CONNECTOR: u32 = 61002;
pub(crate) const ROTARY_CARRIER: u32 = 61003;

/// All three one-cell modules share the catalog and inertia of the 2010 cube.
pub(crate) fn physical_template(block_type: u32) -> u32 {
    match block_type {
        ROTARY_AXIS | ROTARY_CONNECTOR | ROTARY_CARRIER => 2010,
        other => other,
    }
}
const SPEED_RAD_PER_SECOND: f64 = std::f64::consts::FRAC_PI_2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RotaryIssueKind {
    MissingCore,
    UnpoweredAxis,
    MisalignedTransmission,
    FixedConnection,
    MultipleDrivers,
    UnsupportedSideTransmission,
}

/// Paths contain actual attachment edges, represented by the endpoint GUIDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RotaryDiagnostic {
    pub(crate) kind: RotaryIssueKind,
    pub(crate) axis_guid: Option<u64>,
    pub(crate) other_axis_guid: Option<u64>,
    pub(crate) block_guid: Option<u64>,
    pub(crate) path: Vec<[u64; 2]>,
}

#[derive(Clone, Debug)]
pub(crate) struct RotaryDriver {
    pub(crate) axis_guid: u64,
    pub(crate) initial_position: [i16; 3],
    pub(crate) axis: [f32; 3],
    pub(crate) chain: Vec<u64>,
    pub(crate) members: Vec<u64>,
    pub(crate) buttons: Vec<u8>,
    pub(crate) blocked: bool,
    initial_blocks: BTreeMap<u64, [i16; 3]>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RotaryAssembly {
    pub(crate) drivers: BTreeMap<u64, RotaryDriver>,
    pub(crate) diagnostics: Vec<RotaryDiagnostic>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RotaryPose {
    pub(crate) guid: u64,
    pub(crate) initial_position: [i16; 3],
    pub(crate) position: [f32; 3],
    /// Rotation in blueprint space to compose with the block's initial rotation.
    pub(crate) delta_rotation: [f32; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RotarySnapshot {
    pub(crate) axis_guid: u64,
    pub(crate) initial_position: [i16; 3],
    pub(crate) angle_rad: f32,
    pub(crate) moving: bool,
    pub(crate) at_seconds: f64,
}

fn is_rotary(kind: u32) -> bool {
    matches!(kind, ROTARY_AXIS | ROTARY_CONNECTOR | ROTARY_CARRIER)
}

fn face(node: &Node, slot: usize) -> Point {
    let (target, inside) = node.points[slot];
    std::array::from_fn(|i| target[i] - inside[i])
}

fn negate(v: Point) -> Point {
    v.map(|value| -value)
}

fn dot(a: Point, b: Point) -> i32 {
    (0..3).map(|i| a[i] * b[i]).sum()
}

fn is_rotation_boundary(kind: u32, axis: Option<Point>, direction: Point) -> bool {
    match (kind, axis) {
        (ROTARY_AXIS, Some(axis)) => direction == axis,
        (ROTARY_CARRIER, Some(axis)) => dot(axis, direction) == 0,
        _ => false,
    }
}

fn fixed_from_core(nodes: &[Node], axes: &[Option<Point>], core: usize) -> Vec<Option<usize>> {
    let mut parent = vec![None; nodes.len()];
    parent[core] = Some(core);
    let mut queue = VecDeque::from([core]);
    while let Some(index) = queue.pop_front() {
        for (slot, next) in nodes[index].links.iter().enumerate() {
            let Some(next) = *next else { continue };
            let direction = face(&nodes[index], slot);
            if is_rotation_boundary(nodes[index].block_type, axes[index], direction)
                || is_rotation_boundary(nodes[next].block_type, axes[next], negate(direction))
            {
                continue;
            }
            if parent[next].is_none() {
                parent[next] = Some(index);
                queue.push_back(next);
            }
        }
    }
    parent
}

fn fixed_path(nodes: &[Node], parent: &[Option<usize>], mut index: usize) -> Vec<[u64; 2]> {
    let mut path = Vec::new();
    while let Some(previous) = parent[index] {
        if previous == index {
            break;
        }
        path.push([nodes[index].guid, nodes[previous].guid]);
        index = previous;
    }
    path
}

fn forward_link(node: &Node, axis: Point) -> Option<usize> {
    node.links.iter().enumerate().find_map(|(slot, next)| {
        (face(node, slot) == axis).then_some(*next).flatten()
    })
}

fn ordinary_component(nodes: &[Node], start: usize) -> BTreeSet<usize> {
    let mut seen = BTreeSet::from([start]);
    let mut queue = VecDeque::from([start]);
    while let Some(index) = queue.pop_front() {
        for next in nodes[index].links.iter().flatten().copied() {
            if !is_rotary(nodes[next].block_type) && seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    seen
}

fn driver_path(nodes: &[Node], driver: &RotaryDriver, block_guid: u64) -> Vec<[u64; 2]> {
    let Some(start) = nodes.iter().position(|node| node.guid == block_guid) else { return Vec::new() };
    let allowed: BTreeSet<u64> = driver.members.iter().chain(&driver.chain).copied().collect();
    let mut parent = vec![None; nodes.len()];
    parent[start] = Some(start);
    let mut queue = VecDeque::from([start]);
    while let Some(index) = queue.pop_front() {
        if nodes[index].guid == driver.axis_guid {
            return fixed_path(nodes, &parent, index);
        }
        for next in nodes[index].links.iter().flatten().copied() {
            if allowed.contains(&nodes[next].guid) && parent[next].is_none() {
                parent[next] = Some(index);
                queue.push_back(next);
            }
        }
    }
    Vec::new()
}

impl RotaryAssembly {
    /// Rebuild after every connection or disconnection using the current plan.
    /// The existing plan retains initial grid positions and skill bindings.
    pub(crate) fn from_blueprint(plan: &BlueprintData) -> Result<Self, String> {
        let nodes = attachment::blueprint_graph(plan)?;
        let mut guids = BTreeSet::new();
        if nodes.iter().any(|node| !guids.insert(node.guid)) {
            return Err("duplicate block GUID in rotary blueprint".to_owned());
        }
        let cores: Vec<_> = nodes.iter().enumerate()
            .filter_map(|(i, node)| combat::is_core(node.block_type).then_some(i)).collect();
        if cores.len() > 1 {
            return Err("multiple cores in rotary blueprint".to_owned());
        }
        let Some(&core) = cores.first() else {
            return Ok(Self {
                drivers: BTreeMap::new(),
                diagnostics: vec![RotaryDiagnostic {
                    kind: RotaryIssueKind::MissingCore,
                    axis_guid: None,
                    other_axis_guid: None,
                    block_guid: None,
                    path: Vec::new(),
                }],
            });
        };
        let axes: Vec<Option<Point>> = nodes.iter().map(|node| {
            if is_rotary(node.block_type) {
                crate::arena_bot_runtime::rotate_ortho_position(node.rotation, [0.0, 0.0, 1.0])
                    .map(|axis| axis.map(|component| component as i32))
            } else {
                None
            }
        }).collect();
        let fixed = fixed_from_core(&nodes, &axes, core);
        let mut result = Self::default();
        let mut claimed_axes = BTreeSet::new();

        for root in 0..nodes.len() {
            if nodes[root].block_type != ROTARY_AXIS || fixed[root].is_none() {
                continue;
            }
            let axis = axes[root].ok_or_else(|| "invalid rotary axis orientation".to_owned())?;
            let root_guid = nodes[root].guid;
            let mut chain = vec![root];
            let mut blocked = false;
            let mut current = root;
            while let Some(next) = forward_link(&nodes[current], axis) {
                if !is_rotary(nodes[next].block_type) {
                    break;
                }
                if axes[next] != Some(axis) {
                    blocked = true;
                    result.diagnostics.push(RotaryDiagnostic {
                        kind: RotaryIssueKind::MisalignedTransmission,
                        axis_guid: Some(root_guid), other_axis_guid: None,
                        block_guid: Some(nodes[next].guid),
                        path: vec![[nodes[current].guid, nodes[next].guid]],
                    });
                    break;
                }
                chain.push(next);
                current = next;
            }
            for &index in &chain {
                if nodes[index].block_type == ROTARY_AXIS {
                    claimed_axes.insert(index);
                }
            }

            let mut members: BTreeSet<usize> = chain.iter().skip(1).copied().collect();
            let mut side_connections = Vec::new();
            for &carrier in chain.iter().filter(|&&i| nodes[i].block_type == ROTARY_CARRIER) {
                for (slot, next) in nodes[carrier].links.iter().enumerate() {
                    let Some(next) = *next else { continue };
                    if dot(axis, face(&nodes[carrier], slot)) != 0 {
                        continue;
                    }
                    if is_rotary(nodes[next].block_type) {
                        blocked = true;
                        result.diagnostics.push(RotaryDiagnostic {
                            kind: RotaryIssueKind::UnsupportedSideTransmission,
                            axis_guid: Some(root_guid), other_axis_guid: None,
                            block_guid: Some(nodes[next].guid),
                            path: vec![[nodes[carrier].guid, nodes[next].guid]],
                        });
                    } else {
                        side_connections.push((carrier, next));
                        members.extend(ordinary_component(&nodes, next));
                    }
                }
            }

            let fixed_side = side_connections.iter().copied()
                .find(|&(_, index)| fixed[index].is_some());
            let fixed_member = fixed_side.map(|(_, index)| index).or_else(|| {
                members.iter().copied().find(|&index| fixed[index].is_some())
            });
            if let Some(index) = fixed_member {
                let mut path = if let Some((carrier, side)) = fixed_side {
                    vec![[nodes[carrier].guid, nodes[side].guid]]
                } else {
                    let mut path = Vec::new();
                    for edge in chain.windows(2) {
                        path.push([nodes[edge[0]].guid, nodes[edge[1]].guid]);
                        if edge[1] == index {
                            break;
                        }
                    }
                    path
                };
                path.extend(fixed_path(&nodes, &fixed, index));
                blocked = true;
                result.diagnostics.push(RotaryDiagnostic {
                    kind: RotaryIssueKind::FixedConnection,
                    axis_guid: Some(root_guid), other_axis_guid: None,
                    block_guid: Some(nodes[index].guid), path,
                });
            }
            // A carrier's axial ordinary neighbour is installable but fixed.
            // A side component reaching it would impose both constraints.
            for &carrier in chain.iter().filter(|&&i| nodes[i].block_type == ROTARY_CARRIER) {
                for (slot, next) in nodes[carrier].links.iter().enumerate() {
                    let Some(next) = *next else { continue };
                    if dot(axis, face(&nodes[carrier], slot)) != 0
                        && !is_rotary(nodes[next].block_type) && members.contains(&next)
                    {
                        blocked = true;
                        result.diagnostics.push(RotaryDiagnostic {
                            kind: RotaryIssueKind::FixedConnection,
                            axis_guid: Some(root_guid), other_axis_guid: None,
                            block_guid: Some(nodes[next].guid),
                            path: vec![[nodes[carrier].guid, nodes[next].guid]],
                        });
                    }
                }
            }

            let buttons: BTreeSet<u8> = plan.skill_plan.iter().filter(|button| {
                chain.iter().any(|&index| nodes[index].block_type == ROTARY_AXIS
                    && button.block_positions.contains(&nodes[index].position.map(f32::from)))
            }).map(|button| button.index).collect();
            let initial_blocks = members.iter().map(|&index| (nodes[index].guid, nodes[index].position)).collect();
            result.drivers.insert(root_guid, RotaryDriver {
                axis_guid: root_guid,
                initial_position: nodes[root].position,
                axis: axis.map(|component| component as f32),
                chain: chain.iter().map(|&index| nodes[index].guid).collect(),
                members: members.iter().map(|&index| nodes[index].guid).collect(),
                buttons: buttons.into_iter().collect(),
                blocked,
                initial_blocks,
            });
        }

        let mut owner = BTreeMap::<u64, u64>::new();
        let mut overlaps = Vec::new();
        for (&axis_guid, driver) in &result.drivers {
            for &guid in &driver.members {
                if let Some(&other_axis) = owner.get(&guid) {
                    if axis_guid != other_axis {
                        overlaps.push((axis_guid, other_axis, guid));
                    }
                } else {
                    owner.insert(guid, axis_guid);
                }
            }
        }
        for (axis_guid, other_axis, guid) in overlaps {
            let mut path = driver_path(&nodes, &result.drivers[&axis_guid], guid);
            path.extend(driver_path(&nodes, &result.drivers[&other_axis], guid));
            if let Some(driver) = result.drivers.get_mut(&axis_guid) { driver.blocked = true; }
            if let Some(driver) = result.drivers.get_mut(&other_axis) { driver.blocked = true; }
            result.diagnostics.push(RotaryDiagnostic {
                kind: RotaryIssueKind::MultipleDrivers,
                axis_guid: Some(axis_guid), other_axis_guid: Some(other_axis),
                block_guid: Some(guid), path,
            });
        }
        for (index, node) in nodes.iter().enumerate() {
            if node.block_type == ROTARY_AXIS && !claimed_axes.contains(&index) {
                result.diagnostics.push(RotaryDiagnostic {
                    kind: RotaryIssueKind::UnpoweredAxis,
                    axis_guid: Some(node.guid), other_axis_guid: None,
                    block_guid: Some(node.guid), path: Vec::new(),
                });
            }
        }
        Ok(result)
    }

    /// Reconstruct a late observer's poses from a room snapshot and its clock.
    pub(crate) fn poses_from_snapshot(
        &self,
        snapshots: &[RotarySnapshot],
        at_seconds: f64,
    ) -> Result<Vec<RotaryPose>, String> {
        let mut poses = Vec::new();
        for (&guid, driver) in &self.drivers {
            if driver.blocked {
                continue;
            }
            let snapshot = snapshots.iter().find(|item| item.axis_guid == guid)
                .ok_or_else(|| format!("missing rotary snapshot for axis {guid}"))?;
            let elapsed = at_seconds - snapshot.at_seconds;
            if snapshot.initial_position != driver.initial_position
                || !snapshot.angle_rad.is_finite() || !elapsed.is_finite() || elapsed < 0.0
            {
                return Err(format!("invalid rotary snapshot for axis {guid}"));
            }
            let angle = f64::from(snapshot.angle_rad)
                + if snapshot.moving { elapsed * SPEED_RAD_PER_SECOND } else { 0.0 };
            append_poses(driver, angle.rem_euclid(std::f64::consts::TAU) as f32, &mut poses);
        }
        Ok(poses)
    }
}

fn append_poses(driver: &RotaryDriver, angle: f32, poses: &mut Vec<RotaryPose>) {
    let (sin, cos) = angle.sin_cos();
    let half_sin = (angle * 0.5).sin();
    let axis = driver.axis;
    let origin = driver.initial_position.map(f32::from);
    let delta_rotation = [axis[0] * half_sin, axis[1] * half_sin, axis[2] * half_sin, (angle * 0.5).cos()];
    for (&member, &initial_position) in &driver.initial_blocks {
        let offset: [f32; 3] = std::array::from_fn(|i| f32::from(initial_position[i]) - origin[i]);
        let cross = [axis[1] * offset[2] - axis[2] * offset[1],
            axis[2] * offset[0] - axis[0] * offset[2],
            axis[0] * offset[1] - axis[1] * offset[0]];
        let projection: f32 = (0..3).map(|i| axis[i] * offset[i]).sum();
        let position = std::array::from_fn(|i| origin[i] + offset[i] * cos
            + cross[i] * sin + axis[i] * projection * (1.0 - cos));
        poses.push(RotaryPose { guid: member, initial_position, position, delta_rotation });
    }
}

#[derive(Clone, Debug, Default)]
struct DriverState {
    angle_rad: f64,
    held_buttons: BTreeSet<u8>,
}

/// Room-owned authoritative state. Caller supplies a monotonic room clock.
#[derive(Clone, Debug)]
pub(crate) struct RotaryRuntime {
    pub(crate) assembly: RotaryAssembly,
    states: BTreeMap<u64, DriverState>,
    now_seconds: f64,
}

impl RotaryRuntime {
    pub(crate) fn new(assembly: RotaryAssembly, now_seconds: f64) -> Self {
        let states = assembly.drivers.keys().map(|&guid| (guid, DriverState::default())).collect();
        Self { assembly, states, now_seconds }
    }

    pub(crate) fn advance(&mut self, now_seconds: f64) -> Result<(), String> {
        let elapsed = now_seconds - self.now_seconds;
        if !elapsed.is_finite() || elapsed < 0.0 {
            return Err("rotary room clock must be finite and monotonic".to_owned());
        }
        for (&guid, state) in &mut self.states {
            if !state.held_buttons.is_empty() && !self.assembly.drivers[&guid].blocked {
                state.angle_rad = (state.angle_rad + elapsed * SPEED_RAD_PER_SECOND)
                    .rem_euclid(std::f64::consts::TAU);
            }
        }
        self.now_seconds = now_seconds;
        Ok(())
    }

    /// Returns the last poses of blocks which ceased to follow a driver, so
    /// the room can retain their pose when it detaches them from the tank.
    pub(crate) fn rebuild(&mut self, assembly: RotaryAssembly, now_seconds: f64) -> Result<Vec<RotaryPose>, String> {
        self.advance(now_seconds)?;
        let old_poses = self.poses();
        let new_members: BTreeSet<u64> = assembly.drivers.values().filter(|driver| !driver.blocked)
            .flat_map(|driver| driver.members.iter().copied()).collect();
        let detached = old_poses.into_iter().filter(|pose| !new_members.contains(&pose.guid)).collect();
        let mut states = BTreeMap::new();
        for (&guid, driver) in &assembly.drivers {
            let state = match (self.assembly.drivers.get(&guid), self.states.get(&guid)) {
                (Some(old), Some(state)) if old.initial_position == driver.initial_position && old.axis == driver.axis => {
                    let mut state = state.clone();
                    if old.chain != driver.chain || old.members != driver.members || driver.blocked {
                        state.held_buttons.clear();
                    } else {
                        state.held_buttons.retain(|button| driver.buttons.contains(button));
                    }
                    state
                }
                _ => DriverState::default(),
            };
            states.insert(guid, state);
        }
        self.assembly = assembly;
        self.states = states;
        Ok(detached)
    }

    /// `button` is SkillButton.index, not key_index.
    pub(crate) fn set_button(&mut self, button: u8, pressed: bool, now_seconds: f64) -> Result<(), String> {
        self.advance(now_seconds)?;
        let matched: Vec<u64> = self.assembly.drivers.iter()
            .filter_map(|(&guid, driver)| driver.buttons.contains(&button).then_some(guid)).collect();
        if matched.is_empty() {
            return Err(format!("rotary button {button} is not bound"));
        }
        if pressed && matched.iter().any(|guid| self.assembly.drivers[guid].blocked) {
            return Err(format!("rotary button {button} has an attachment conflict"));
        }
        for guid in matched {
            let state = self.states.get_mut(&guid).ok_or_else(|| "missing rotary state".to_owned())?;
            if pressed { state.held_buttons.insert(button); } else { state.held_buttons.remove(&button); }
        }
        Ok(())
    }

    pub(crate) fn reset(&mut self, now_seconds: f64) -> Result<(), String> {
        self.advance(now_seconds)?;
        for state in self.states.values_mut() { *state = DriverState::default(); }
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> Vec<RotarySnapshot> {
        self.assembly.drivers.iter().map(|(&guid, driver)| {
            let state = &self.states[&guid];
            RotarySnapshot {
                axis_guid: guid, initial_position: driver.initial_position,
                angle_rad: state.angle_rad as f32,
                moving: !state.held_buttons.is_empty() && !driver.blocked,
                at_seconds: self.now_seconds,
            }
        }).collect()
    }

    pub(crate) fn poses(&self) -> Vec<RotaryPose> {
        let mut poses = Vec::new();
        for (&guid, driver) in &self.assembly.drivers {
            if !driver.blocked {
                append_poses(driver, self.states[&guid].angle_rad as f32, &mut poses);
            }
        }
        poses
    }
}
