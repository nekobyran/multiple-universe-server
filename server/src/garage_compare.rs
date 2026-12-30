//! Strict two-blueprint garage comparison.
//!
//! Mass and center use the same recovered catalog and barycentre path as
//! Game1000. Rated thrust is only wheel torque / radius plus recovered jet
//! force. Speed is deliberately not read here, and absent data stays `None`
//! instead of becoming a fabricated zero.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::arena::combat::{CombatCatalog, is_core};
use crate::arena_messages::strict_blueprint_center;
use crate::trial_messages::{BlueprintBlock, BlueprintData, StaticBlueprintData};

/// The current private-server Newton conversion. The client receives the
/// resulting ratio only as a comparison metric, not as an official value.
const FORCE_UNIT: f32 = 10.0;
const GRAVITY: f32 = 300.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub code: &'static str,
    pub status: &'static str,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VehicleReport {
    pub id: u32,
    pub name: String,
    pub garage_mode: u32,
    pub block_count: usize,
    pub mass: Option<f32>,
    /// World-space x/y/z in scene units.
    pub center: Option<[f32; 3]>,
    pub rated_thrust: Option<f32>,
    pub thrust_to_weight: Option<f32>,
    pub wheel_count: usize,
    pub jet_count: usize,
    pub sortie_ready: bool,
    pub checks: Vec<Check>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl VehicleReport {
    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|check| {
                json!({
                    "code": check.code,
                    "status": check.status,
                    "message": check.message,
                })
            })
            .collect();
        json!({
            "id": self.id,
            "name": &self.name,
            "garage_mode": self.garage_mode,
            "block_count": self.block_count,
            "mass": self.mass,
            "center": self.center,
            "rated_thrust": self.rated_thrust,
            "thrust_to_weight": self.thrust_to_weight,
            "wheel_count": self.wheel_count,
            "jet_count": self.jet_count,
            "sortie_ready": self.sortie_ready,
            "checks": checks,
            "errors": &self.errors,
            "warnings": &self.warnings,
            "thrust_basis": "recovered_wheel_torque_and_jet_force",
        })
    }
}

fn runtime_plan(plan: &StaticBlueprintData) -> BlueprintData {
    BlueprintData {
        id: plan.id,
        name: plan.name.clone(),
        painting_plans: Vec::new(),
        plan: plan
            .plan
            .iter()
            .enumerate()
            .map(|(index, block)| BlueprintBlock {
                id: index as u64 + 1,
                block_type: block.block_type,
                rotation: block.rotation,
                position: block.position.clone(),
            })
            .collect(),
        skill_plan: Vec::new(),
        skin_plans: Vec::new(),
        decal_plans: Vec::new(),
        trumpet_plans: Vec::new(),
    }
}

fn block_types(types: &BTreeSet<u32>) -> String {
    types
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn check(code: &'static str, status: &'static str, message: String) -> Check {
    Check {
        code,
        status,
        message,
    }
}

/// Inspect one immutable saved blueprint. A failed structural or data check
/// makes `sortie_ready` false; a missing propulsion rating is only a warning
/// because garage validity itself does not require a movement module.
pub fn inspect(catalog: &CombatCatalog, plan: &StaticBlueprintData) -> VehicleReport {
    let garage_mode = crate::blueprints::garage_mode(plan.id);
    let runtime = runtime_plan(plan);
    let name = String::from_utf8_lossy(&plan.name).into_owned();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let mut total_mass = 0.0_f64;
    let mut missing_mass = BTreeSet::new();
    let mut invalid_mass = BTreeSet::new();
    for block in &plan.plan {
        match catalog.physics_mass(garage_mode, block.block_type) {
            Some(mass) if mass.is_finite() && mass >= 0.0 => {
                total_mass += f64::from(mass);
            }
            Some(_) => {
                invalid_mass.insert(block.block_type);
            }
            None => {
                missing_mass.insert(block.block_type);
            }
        }
    }
    if !missing_mass.is_empty() {
        errors.push(format!(
            "无法计算质量：缺少方块 {} 的质量数据",
            block_types(&missing_mass)
        ));
    }
    if !invalid_mass.is_empty() {
        errors.push(format!(
            "无法计算质量：方块 {} 的质量数据无效",
            block_types(&invalid_mass)
        ));
    }
    if plan.plan.is_empty() || total_mass <= 0.0 {
        errors.push("无法计算质量：蓝图没有正质量方块".to_owned());
    }
    let mass = if plan.plan.is_empty()
        || !missing_mass.is_empty()
        || !invalid_mass.is_empty()
        || total_mass <= 0.0
    {
        None
    } else {
        Some(total_mass as f32)
    };

    let center = if plan.plan.is_empty() {
        None
    } else {
        match strict_blueprint_center(catalog, &runtime) {
            Ok(value) => Some(value),
            Err(error) => {
                errors.push(format!("无法计算重心：{error}"));
                None
            }
        }
    };

    let mut wheel_count = 0usize;
    let mut jet_count = 0usize;
    let mut total_thrust = 0.0_f64;
    let mut thrust_incomplete = false;
    for block in &plan.plan {
        if is_core(block.block_type) {
            continue;
        }
        let Some(spec) = catalog.wheel_spec(garage_mode, block.block_type) else {
            continue;
        };
        if spec.max_torque <= 0.0 {
            continue;
        }
        if !spec.max_torque.is_finite() || !spec.radius.is_finite() || spec.radius <= 0.0 {
            errors.push(format!(
                "无法计算额定推力：方块 {} 的轮组参数无效",
                block.block_type
            ));
            thrust_incomplete = true;
            continue;
        }
        total_thrust += f64::from(
            spec.max_torque * crate::arena_bots::WHEEL_SCENE_SCALE / spec.radius,
        );
        wheel_count += 1;
    }
    for jet in catalog.hercules.equipped_jets(&runtime) {
        if !jet.config.force.is_finite() || jet.config.force <= 0.0 {
            errors.push(format!(
                "无法计算额定推力：方块 {} 的喷气参数无效",
                jet.block_type_id
            ));
            thrust_incomplete = true;
            continue;
        }
        total_thrust += f64::from(jet.config.force * FORCE_UNIT);
        jet_count += 1;
    }
    let rated_thrust = if !thrust_incomplete
        && wheel_count + jet_count > 0
        && total_thrust.is_finite()
        && total_thrust > 0.0
    {
        Some(total_thrust as f32)
    } else {
        None
    };
    if rated_thrust.is_none() && !thrust_incomplete {
        warnings.push("无法计算额定推重比：蓝图未配置带额定推力的喷气或动力轮".to_owned());
    }
    let thrust_to_weight = match (mass, rated_thrust) {
        (Some(mass), Some(thrust)) if mass.is_finite() && mass > 0.0 => {
            let weight = mass * GRAVITY;
            (weight.is_finite() && weight > 0.0).then_some(thrust / weight)
        }
        _ => None,
    };

    let core_blocks: Vec<_> = plan
        .plan
        .iter()
        .filter(|block| is_core(block.block_type))
        .collect();
    let core_ok = core_blocks.len() == 1;
    let core_rotation_ok = core_ok && core_blocks[0].rotation == 0;
    if !core_ok {
        errors.push("出战检查失败：蓝图必须且只能有一个核心".to_owned());
    } else if !core_rotation_ok {
        errors.push("出战检查失败：核心朝向必须为 0".to_owned());
    }
    if name.trim().is_empty() {
        warnings.push("蓝图名称为空，仅影响列表显示".to_owned());
    }

    let mut checks = Vec::new();
    checks.push(check(
        "blocks",
        if plan.plan.is_empty() { "fail" } else { "pass" },
        if plan.plan.is_empty() {
            "蓝图没有方块".to_owned()
        } else {
            format!("共 {} 个方块", plan.plan.len())
        },
    ));
    checks.push(check(
        "core",
        if core_ok { "pass" } else { "fail" },
        format!("核心数量：{}", core_blocks.len()),
    ));
    if core_ok {
        checks.push(check(
            "core_rotation",
            if core_rotation_ok { "pass" } else { "fail" },
            if core_rotation_ok {
                "核心朝向有效".to_owned()
            } else {
                "核心朝向必须为 0".to_owned()
            },
        ));
    }
    checks.push(check(
        "mass",
        if mass.is_some() { "pass" } else { "fail" },
        if mass.is_some() {
            "质量已按车库目录求和".to_owned()
        } else {
            "质量无法完整计算".to_owned()
        },
    ));
    checks.push(check(
        "center",
        if center.is_some() { "pass" } else { "fail" },
        if center.is_some() {
            "重心已按旋转占格计算".to_owned()
        } else {
            "重心无法完整计算".to_owned()
        },
    ));
    checks.push(check(
        "propulsion",
        if rated_thrust.is_some() {
            "pass"
        } else {
            "warn"
        },
        format!("动力轮 {wheel_count}，喷气 {jet_count}"),
    ));
    if !name.trim().is_empty() {
        checks.push(check("name", "pass", "蓝图名称有效".to_owned()));
    } else {
        checks.push(check("name", "warn", "蓝图名称为空".to_owned()));
    }
    let sortie_ready = checks.iter().all(|entry| entry.status != "fail");

    VehicleReport {
        id: plan.id,
        name,
        garage_mode,
        block_count: plan.plan.len(),
        mass,
        center,
        rated_thrust,
        thrust_to_weight,
        wheel_count,
        jet_count,
        sortie_ready,
        checks,
        errors,
        warnings,
    }
}

pub fn compare(
    catalog: &CombatCatalog,
    first: &StaticBlueprintData,
    second: &StaticBlueprintData,
) -> Value {
    json!({
        "first": inspect(catalog, first).to_json(),
        "second": inspect(catalog, second).to_json(),
    })
}


