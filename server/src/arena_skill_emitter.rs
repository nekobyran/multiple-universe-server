//! Launch a room-owned native emitter from an equipped player's synced barrel.

use super::{CombatCatalog, CombatRequest, EquippedWeapon, grid_position_key};
use crate::arena::{ArenaMember, volley};
use crate::arena_messages::{self, EmitterCreate};
use crate::client_gameplay::ClientSnapshot;
use crate::trial_messages::BlueprintBlock;

impl super::BarrelSnapshot {
    pub(crate) fn selected_or_only(&self) -> Option<usize> {
        match self.selected {
            -1 if self.positions.len() == 1 && self.directions.len() == 1 => Some(0),
            index => usize::try_from(index).ok(),
        }
    }
}

pub(crate) fn manages(weapon_type: u32) -> bool {
    super::quantum::manages(weapon_type)
        || super::shock::manages(weapon_type)
        || super::mines::manages(weapon_type)
        || super::emp_trap::manages(weapon_type, weapon_type)
        || super::bombardment::manages(weapon_type, weapon_type)
        || crate::identity::identity_guide_3604010::manages(weapon_type, weapon_type)
        || crate::identity::identity_cluster_tracker::manages(weapon_type, weapon_type)
        || weapon_type == crate::arena_cluster_tracker::VARIANT_SKILL
        || crate::identity::identity_flash::manages(weapon_type)
        || crate::identity_detector_flight::manages(weapon_type)
        || crate::arena_remote_bomb::manages(weapon_type)
}

pub(crate) struct AmmoLaunch {
    pub(crate) shot: volley::LauncherShot,
    pub(crate) frames: [Vec<u8>; 2],
}

pub(crate) struct SkillEmitter {
    pub(crate) guid: u64,
    pub(crate) owner: u64,
    pub(crate) block: u64,
    pub(crate) weapon_type: u32,
    pub(crate) skin: u32,
    pub(crate) direction: [f32; 3],
    pub(crate) pose: ClientSnapshot,
}

impl SkillEmitter {
    /// Use exactly the same physical mount and direction checks for launch
    /// selection and for the eventual emitter. No entity is created here.
    pub(crate) fn barrel_pose(
        member: &ArenaMember,
        block: &BlueprintBlock,
        index: usize,
    ) -> Option<([f32; 3], [f32; 3])> {
        let barrel = member.barrels.get(&block.id)?;
        let offset = grid_position_key(<[i16; 3]>::try_from(block.position.as_slice()).ok()?);
        let mount = volley::block_world_position(member.snapshot, offset);
        Self::checked_barrel_pose(barrel, index, mount)
    }

    pub(crate) fn checked_barrel_pose(
        barrel: &super::BarrelSnapshot,
        index: usize,
        mount: [f32; 3],
    ) -> Option<([f32; 3], [f32; 3])> {
        let origin = *barrel.positions.get(index)?;
        let raw = *barrel.directions.get(index)?;
        let muzzle_offset_sq = (0..3)
            .map(|axis| (origin[axis] - mount[axis]).powi(2))
            .sum::<f32>();
        let norm = raw.iter().map(|value| value * value).sum::<f32>().sqrt();
        // The private tolerance permits socket and pose differences while
        // keeping the reported muzzle on the equipped vehicle.
        if !muzzle_offset_sq.is_finite()
            || muzzle_offset_sq > 50.0_f32.powi(2)
            || !norm.is_finite()
            || norm < 1e-4
        {
            return None;
        }
        Some((origin, raw.map(|value| value / norm)))
    }

    /// Mines, EMP and flash rounds share the same launch metadata as
    /// grenades, even where the emitter has no muzzle effect.
    pub(crate) fn prepare_ammunition(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
    ) -> Option<(Self, AmmoLaunch)> {
        let CombatRequest::Skill { extra_kwargs, .. } = request else { return None };
        let action_id = catalog.emitter_action_id_for(&weapon.config)?;
        let speed = catalog.actions.get(action_id)?.get("force")?.as_f64()? as f32
            * volley::BLOCK_SIZE;
        if !speed.is_finite() || speed <= 0.0 {
            return None;
        }
        let barrel = member.barrels.get(&block.id)?;
        let index = barrel.selected_or_only()?;
        let (origin, direction) = Self::barrel_pose(member, block, index)?;
        let hash = grid_position_key(<[i16; 3]>::try_from(block.position.as_slice()).ok()?);
        let mount = volley::block_world_position(member.snapshot, hash);
        let shot = volley::LauncherShot::new(
            block.block_type, weapon.weapon_type_id, hash, mount, index as u32, origin, direction,
            crate::arena_skills::block_skin_type(&member.plan, block.id),
            extra_kwargs.get("button_aggregate").and_then(serde_json::Value::as_bool),
        );
        let (emitter, frames) = Self::prepare_from_barrel_velocity(
            catalog, member, block, weapon, request, action_id, origin, direction,
            direction.map(|value| speed * value), Some(shot),
        )?;
        Some((emitter, AmmoLaunch { shot, frames }))
    }

    pub(crate) fn prepare(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
    ) -> Option<(Self, [Vec<u8>; 2])> {
        let action_id = catalog.emitter_action_id_for(&weapon.config)?;
        let force = catalog
            .actions
            .get(action_id)?
            .get("force")?
            .as_f64()? as f32;
        Self::prepare_with_action(
            catalog,
            member,
            block,
            weapon,
            request,
            force * volley::BLOCK_SIZE,
            action_id,
        )
    }

    pub(crate) fn prepare_with_speed(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
        speed: f32,
    ) -> Option<(Self, [Vec<u8>; 2])> {
        let action_id = catalog.emitter_action_id_for(&weapon.config)?;
        Self::prepare_with_action(catalog, member, block, weapon, request, speed, action_id)
    }

    /// Explicit action selection preserves the physical and weapon identifiers.
    /// Callers must document any compatibility action chosen for another row.
    pub(crate) fn prepare_with_action(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
        speed: f32,
        action_id: &str,
    ) -> Option<(Self, [Vec<u8>; 2])> {
        let barrel = member.barrels.get(&block.id)?;
        let index = if super::quantum::manages(weapon.weapon_type_id)
            || super::shock::manages(weapon.weapon_type_id)
            || super::mines::manages(weapon.weapon_type_id)
            || super::emp_trap::manages(block.block_type, weapon.weapon_type_id)
            || super::emp_trap::venture::manages(block.block_type, weapon.weapon_type_id)
            || crate::identity::identity_flash::manages(weapon.weapon_type_id)
            || crate::identity_detector_flight::manages(weapon.weapon_type_id)
        {
            barrel.selected_or_only()?
        } else {
            usize::try_from(barrel.selected).ok()?
        };
        Self::prepare_from_barrel(catalog, member, block, weapon, request, (action_id, speed), index)
    }

    pub(crate) fn prepare_from_barrel(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
        (action_id, speed): (&str, f32),
        index: usize,
    ) -> Option<(Self, [Vec<u8>; 2])> {
        if !speed.is_finite() || speed <= 0.0 {
            return None;
        }
        let (origin, direction) = Self::barrel_pose(member, block, index)?;
        let velocity = direction.map(|value| value * speed);
        Self::prepare_from_barrel_velocity(
            catalog,
            member,
            block,
            weapon,
            request,
            action_id,
            origin,
            direction,
            velocity,
            None,
        )
    }

    /// Same native emitter creation as `prepare_from_barrel`, but the caller
    /// supplies the complete initial velocity. Guided rows such as the hive
    /// add `up_force` to the forward launch speed before the first Game110.
    pub(crate) fn prepare_from_barrel_with_velocity(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
        action_id: &str,
        index: usize,
        velocity: [f32; 3],
    ) -> Option<(Self, [Vec<u8>; 2])> {
        if !velocity.iter().all(|value| value.is_finite()) {
            return None;
        }
        let (origin, direction) = Self::barrel_pose(member, block, index)?;
        Self::prepare_from_barrel_velocity(
            catalog,
            member,
            block,
            weapon,
            request,
            action_id,
            origin,
            direction,
            velocity,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_from_barrel_velocity(
        catalog: &CombatCatalog,
        member: &ArenaMember,
        block: &BlueprintBlock,
        weapon: &EquippedWeapon,
        request: &CombatRequest,
        action_id: &str,
        origin: [f32; 3],
        direction: [f32; 3],
        velocity: [f32; 3],
        shot: Option<volley::LauncherShot>,
    ) -> Option<(Self, [Vec<u8>; 2])> {
        let CombatRequest::Skill { extra_kwargs, .. } = request else {
            return None;
        };
        let action = catalog.actions.get(action_id)?;
        if action.get("template")?.as_str()? != "emit"
            || action.get("client_perform")?.as_u64()? != 0
        {
            return None;
        }
        let owner = member.player.id.get() as u64;
        let guid = crate::world::next_entity_guid();
        let skin = crate::arena_skills::block_skin_type(&member.plan, block.id);
        let pose = ClientSnapshot {
            frame_cnt: member.snapshot.frame_cnt,
            pos: origin,
            rotation: volley::player_emitter_rotation(direction),
            velocity,
            angular_velocity: [0.0; 3],
            grounded: 0,
            in_contact: 0,
        };
        let extra = if let Some(shot) = shot {
            shot.body_extra()
        } else {
            volley::player_emitter_extra(
                extra_kwargs.get("button_aggregate").and_then(serde_json::Value::as_bool),
            )
        };
        let emitter = Self {
            guid,
            owner,
            block: block.id,
            weapon_type: weapon.weapon_type_id,
            skin,
            direction,
            pose,
        };
        let frames = emitter.launch_frames(action_id, &extra).ok()?;
        Some((emitter, frames))
    }

    pub(crate) fn launch_frames(
        &self,
        action_id: &str,
        extra: &[u8],
    ) -> Result<[Vec<u8>; 2], crate::fields::FieldError> {
        let create = arena_messages::create_emitter(&EmitterCreate {
            guid: self.guid,
            owner_id: self.owner,
            weapon_id: self.block,
            weapon_type: self.weapon_type,
            skin_type: self.skin,
            action_type_id: action_id.as_bytes(),
            combat_type: -1,
            pos: self.pose.pos,
            rot: self.pose.rotation,
            extra_args: extra,
        })?;
        Ok([create, arena_messages::physics_full(self.guid, &self.pose)])
    }
}
