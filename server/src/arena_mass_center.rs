//! Mass centers recovered from original Game1000 blueprints.

use crate::arena::combat::CombatCatalog;
use crate::trial_messages::BlueprintData;

#[path = "arena_barycenter_data.rs"]
mod data;
#[path = "arena_occupied_ranges_data.rs"]
mod occupied;

pub(super) struct MassCenter {
    pub horizontal: [f32; 2],
    pub vertical: Result<f32, String>,
    /// Unlowered center of mass used by the inertia tensor and impulse torque.
    pub mass_center: [f32; 3],
    pub inertia: [f32; 3],
}

/// An empty plan keeps the existing center. Missing mass or barycenter keeps
/// both existing components, while missing occupied geometry only keeps Y.
pub(super) fn centers(
    catalog: &CombatCatalog,
    garage_mode: u32,
    plan: &BlueprintData,
) -> Result<Option<MassCenter>, String> {
    if plan.plan.is_empty() {
        return Ok(None);
    }
    let mut total = 0.0_f64;
    let mut weighted = [0.0_f64; 3];
    let mut second = [0.0_f64; 3];
    let mut lowest_occupied = Ok(f64::INFINITY);
    for block in &plan.plan {
        let template = crate::arena::rotary::physical_template(block.block_type);
        let index = data::BARYCENTERS
            .binary_search_by_key(&template, |row| row.0)
            .map_err(|_| format!("missing barycenter for block {}", block.block_type))?;
        let mass = catalog
            .physics_mass(garage_mode, block.block_type)
            .ok_or_else(|| format!("missing mass for block {}", block.block_type))?;
        let position: [i16; 3] = block
            .position
            .as_slice()
            .try_into()
            .map_err(|_| format!("invalid position for block {}", block.block_type))?;
        let offset = crate::arena_bot_runtime::rotate_ortho_position(
            block.rotation,
            data::BARYCENTERS[index].1,
        )
        .ok_or_else(|| format!("invalid rotation for block {}", block.block_type))?;
        if !mass.is_finite() || mass < 0.0 {
            return Err(format!("invalid mass for block {}", block.block_type));
        }
        let mass = f64::from(mass);
        total += mass;
        let local = part_moments(index)?;
        for axis in 0..3 {
            let coordinate = f64::from(position[axis]) * 10.0 + f64::from(offset[axis]);
            weighted[axis] += mass * coordinate;
            second[axis] += mass * (coordinate * coordinate + local[axis]);
        }
        if let Ok(current_min) = &mut lowest_occupied {
            match occupied::OCCUPIED_RANGES.binary_search_by_key(&template, |row| row.0) {
                Ok(range_index) => {
                    let range = occupied::OCCUPIED_RANGES[range_index].1;
                    let low = range.map(|bounds| f32::from(bounds[0]));
                    let high = range.map(|bounds| f32::from(bounds[1]));
                    // Every orthogonal basis is a signed permutation, so Y is
                    // determined by one local axis at either range endpoint.
                    let rotate = |point| {
                        crate::arena_bot_runtime::rotate_ortho_position(block.rotation, point)
                            .expect("block rotation was already checked")
                    };
                    let local_y = rotate(low)[1].min(rotate(high)[1]);
                    *current_min = (*current_min).min(f64::from(position[1]) + f64::from(local_y));
                }
                Err(_) => {
                    lowest_occupied = Err(format!(
                        "missing occupied range for block {}",
                        block.block_type
                    ));
                }
            }
        }
    }
    if total <= 0.0 {
        return Err("blueprint has no positive mass".to_owned());
    }
    // The lowered drive center is a separate wire field. Do not use it as
    // the pivot of the parallel-axis term, especially on tall assemblies.
    let center = weighted.map(|v| v / total);
    let [x, y, z]: [f64; 3] =
        std::array::from_fn(|axis| second[axis] - weighted[axis] * center[axis]);
    Ok(Some(MassCenter {
        horizontal: [center[0] as f32, center[2] as f32],
        vertical: lowest_occupied
            .map(|lowest| (0.4 * center[1] + 6.0 * lowest - 3.0) as f32),
        mass_center: center.map(|value| value as f32),
        inertia: [y + z, x + z, x + y].map(|v| v as f32),
    }))
}

/// Intrinsic second moments per unit mass about the vehicle origin. Each
/// occupied grid cell contributes its variance and its own ten-unit cube
/// variance, plus the squared local barycenter offset. The 49 multi-block
/// official samples match unrotated local moments even when the block is
/// rotated; rotating this intrinsic term raises the worst error to ~12%.
fn part_moments(index: usize) -> Result<[f64; 3], String> {
    use std::sync::OnceLock;
    static CACHE: [OnceLock<Result<[f64; 3], String>>; data::BARYCENTERS.len()] =
        [const { OnceLock::new() }; data::BARYCENTERS.len()];
    CACHE[index].get_or_init(|| {
        let (kind, barycenter) = data::BARYCENTERS[index];
        let shape = crate::arena::attachment::block_geometry(kind, [0; 3], 0)?;
        if shape.cells.is_empty() {
            return Err(format!("no occupied cells for block {kind}"));
        }
        let count = shape.cells.len() as f64;
        let mut sum = [0.0; 3];
        let mut squares = [0.0; 3];
        for cell in shape.cells {
            for axis in 0..3 {
                let value = f64::from(cell[axis]);
                sum[axis] += value;
                squares[axis] += value * value;
            }
        }
        Ok(std::array::from_fn(|axis| {
            let variance = squares[axis] / count - (sum[axis] / count).powi(2);
            let barycenter = f64::from(barycenter[axis]);
            100.0 * (variance + 1.0 / 12.0) + barycenter * barycenter
        }))
    }).clone()
}


