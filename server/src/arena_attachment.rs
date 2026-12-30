//! Private-server reconstruction of the editor's attachment graph.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::combat::{self, BlockHealth};
use crate::trial_messages::BlueprintData;

#[path = "arena_attachment_data.rs"]
mod data;

pub(crate) type Point = [i32; 3];

impl super::ArenaRoom {
    /// Stop attached effects while the receiving clients still own the block.
    /// Detached children precede the broken parent, just as in Game1022.
    pub(super) fn stop_detached_skills(
        &mut self,
        ticket: super::MemberId,
        removed: &[u64],
    ) -> Vec<crate::arena_infinite::ArenaFrame> {
        use crate::arena_infinite::ArenaFrame;
        let mut frames = Vec::new();
        let now = std::time::Instant::now();
        let member = self.members.get_mut(&ticket).expect("settled member");
        let owner = member.player.id.get() as u64;
        let mut stops = Vec::new();
        for &block in removed.iter().skip(1).chain(removed.first()) {
            let skill = member.skills.remove(&block);
            let fire = self.fireguns.stop(ticket, block);
            let balloon = self.balloon_bombs.stop(ticket, block);
            let link = self.magnets.cancel(ticket, block);
            let magnet = !link.finished.is_empty();
            frames.extend(link.frames);
            let rope = self.tethers.cancel(ticket, block, member.snapshot.frame_cnt, now);
            let tethered = !rope.broadcast.is_empty();
            for issue in rope.issues {
                eprintln!("tether detach: {issue:?}");
            }
            frames.extend(rope.targeted.into_iter().map(|f| ArenaFrame {
                to: Some(owner), body: f.body,
            }));
            frames.extend(rope.broadcast.into_iter().map(|body| ArenaFrame { to: None, body }));
            if let Some(body) = self.charge_rays.cancel(ticket, block) {
                frames.push(ArenaFrame { to: None, body });
            }
            if fire || balloon || magnet || tethered
                || skill.is_some_and(|state| state.active_on_detach(now))
            {
                stops.push(combat::block_message(367, block));
            }
        }
        if !stops.is_empty() {
            for (other, observer) in &self.members {
                if *other != ticket && observer.entered {
                    let to = Some(observer.player.id.get() as u64);
                    frames.extend(stops.iter().cloned().map(|body| ArenaFrame { to, body }));
                }
            }
        }
        frames
    }
}

pub(crate) struct BlockGeometry {
    pub(crate) cells: Vec<Point>,
    pub(crate) points: Vec<(Point, Point)>,
}

/// Local box centres and half extents in grid units. Solid rectangles need
/// one box. Non-rectangular parts keep the holes used by the editor.
pub(crate) fn occupied_boxes(block_type: u32, rotation: u8) -> Option<Vec<([f32; 3], [f32; 3])>> {
    let template = super::rotary::physical_template(block_type);
    let index = data::ROWS.binary_search_by_key(&template, |row| row.0).ok()?;
    let (_, bounds, _, holes) = data::ROWS[index];
    let rotate = |p| crate::arena_bot_runtime::rotate_ortho_position(rotation, p);
    if holes.is_empty() {
        let lo = rotate(bounds.map(|range| f32::from(range[0])))?;
        let hi = rotate(bounds.map(|range| f32::from(range[1])))?;
        let center = std::array::from_fn(|i| (lo[i] + hi[i]) * 0.5);
        let half = std::array::from_fn(|i| ((hi[i] - lo[i]).abs() + 1.0) * 0.5);
        return Some(vec![(center, half)]);
    }
    let mut boxes = Vec::new();
    for x in bounds[0][0]..=bounds[0][1] {
        for y in bounds[1][0]..=bounds[1][1] {
            for z in bounds[2][0]..=bounds[2][1] {
                let cell = [x, y, z];
                if !holes.contains(&cell) {
                    boxes.push((rotate(cell.map(f32::from))?, [0.5; 3]));
                }
            }
        }
    }
    Some(boxes)
}

pub(crate) struct Node {
    pub(crate) guid: u64,
    pub(crate) block_type: u32,
    pub(crate) position: [i16; 3],
    pub(crate) rotation: u8,
    pub(crate) hash: u32,
    pub(crate) cells: Vec<Point>,
    // Each pair is the target cell followed by the owner's cell at this AP.
    pub(crate) points: Vec<(Point, Point)>,
    pub(crate) links: Vec<Option<usize>>,
}

fn point(position: [i16; 3], rotation: u8, local: [i8; 3]) -> Option<Point> {
    let local = local.map(f32::from);
    let rotated = crate::arena_bot_runtime::rotate_ortho_position(rotation, local)?;
    Some(std::array::from_fn(|axis| {
        i32::from(position[axis]) + rotated[axis] as i32
    }))
}

pub(crate) fn block_geometry(
    block_type: u32,
    position: [i16; 3],
    rotation: u8,
) -> Result<BlockGeometry, String> {
    let (_, bounds, attach, empty): data::Row = match block_type {
        // Original server extension, not a recovered original-client block.
        61001 | 61002 => (block_type, [[0, 0]; 3], &[[0, 0, -1], [0, 0, 1]], &[]),
        61003 => (block_type, [[0, 0]; 3], &[
            [0, 0, -1], [0, 0, 1], [-1, 0, 0], [1, 0, 0], [0, -1, 0], [0, 1, 0],
        ], &[]),
        _ => {
            let row = data::ROWS.binary_search_by_key(&block_type, |row| row.0)
                .map_err(|_| format!("missing attachment geometry for block {block_type}"))?;
            data::ROWS[row]
        }
    };
    let transform = |local| point(position, rotation, local)
        .ok_or_else(|| format!("invalid rotation for block {block_type}"));
    let mut cells = Vec::new();
    for x in bounds[0][0]..=bounds[0][1] {
        for y in bounds[1][0]..=bounds[1][1] {
            for z in bounds[2][0]..=bounds[2][1] {
                let local = [x, y, z];
                if !empty.contains(&local) {
                    cells.push(transform(local)?);
                }
            }
        }
    }
    let mut points = Vec::with_capacity(attach.len());
    for &ap in attach {
        let mut inside = ap;
        for axis in 0..3 {
            if inside[axis] < bounds[axis][0] {
                inside[axis] += 1;
            } else if inside[axis] > bounds[axis][1] {
                inside[axis] -= 1;
            }
        }
        points.push((transform(ap)?, transform(inside)?));
    }
    Ok(BlockGeometry { cells, points })
}

fn reachable(nodes: &[Node], root: usize, removed: Option<usize>) -> BTreeSet<usize> {
    let mut seen = BTreeSet::from([root]);
    let mut queue = VecDeque::from([root]);
    while let Some(current) = queue.pop_front() {
        for next in nodes[current].links.iter().flatten().copied() {
            if Some(next) != removed && seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    seen
}

/// Builds the editor attachment graph in blueprint order. Both attachment
/// points must face each other; mere adjacency does not produce a link.
pub(crate) fn blueprint_graph(plan: &BlueprintData) -> Result<Vec<Node>, String> {
    let mut nodes = Vec::with_capacity(plan.plan.len());
    for block in &plan.plan {
        let position: [i16; 3] = block.position.as_slice().try_into()
            .map_err(|_| format!("invalid position for block {}", block.block_type))?;
        let BlockGeometry { cells, points } = block_geometry(block.block_type, position, block.rotation)?;
        nodes.push(Node {
            guid: block.id,
            block_type: block.block_type,
            position,
            rotation: block.rotation,
            hash: combat::grid_position_key(position),
            cells,
            links: vec![None; points.len()],
            points,
        });
    }

    // Match add_block_table_cell and link_block in blueprint order. The
    // editor keeps the first occupant when cells overlap.
    let mut occupied = BTreeMap::<Point, usize>::new();
    for index in 0..nodes.len() {
        for &cell in &nodes[index].cells {
            occupied.entry(cell).or_insert(index);
        }
        for ap in 0..nodes[index].points.len() {
            let (target, inside) = nodes[index].points[ap];
            let Some(other) = occupied.get(&target).copied() else { continue };
            if other == index {
                continue;
            }
            let Some(other_ap) = nodes[other].points.iter().enumerate().find_map(|(slot, point)| {
                (nodes[other].links[slot].is_none() && point.0 == inside).then_some(slot)
            }) else { continue };
            nodes[index].links[ap] = Some(other);
            nodes[other].links[other_ap] = Some(index);
        }
    }
    Ok(nodes)
}

/// Returns the hit block and only those blocks newly separated from the root.
/// The original client computes this graph for editor tanks, not combat tanks.
pub(super) fn detached(
    plan: &BlueprintData,
    health: &BTreeMap<u32, BlockHealth>,
    hit_guid: u64,
) -> Result<Vec<(u32, u64)>, String> {
    let nodes = blueprint_graph(plan)?;
    let mut root = None;
    let mut hit = None;
    for (index, node) in nodes.iter().enumerate() {
        let live = health.get(&node.hash).ok_or_else(|| format!("missing health for block {}", node.block_type))?;
        if live.block_guid != node.guid || (live.hp == 0 && node.guid != hit_guid) {
            return Err(format!("inconsistent health for block {}", node.block_type));
        }
        if combat::is_core(node.block_type) && root.replace(index).is_some() {
            return Err("multiple roots in blueprint".to_owned());
        }
        if node.guid == hit_guid {
            hit = Some(index);
        }
    }
    let root = root.ok_or_else(|| "missing root in blueprint".to_owned())?;
    let hit = hit.ok_or_else(|| "hit block absent from blueprint".to_owned())?;
    if root == hit {
        return Err("root destruction is not handled by this path".to_owned());
    }

    let before = reachable(&nodes, root, None);
    let after = reachable(&nodes, root, Some(hit));
    let mut removed = vec![(nodes[hit].hash, nodes[hit].guid)];
    removed.extend(before.difference(&after)
        .copied()
        .filter(|&index| index != hit)
        .map(|index| (nodes[index].hash, nodes[index].guid)));
    Ok(removed)
}
