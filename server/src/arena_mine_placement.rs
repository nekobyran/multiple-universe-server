//! Moving phase of the 6010-family minelayer, before a mine is placed.
//!
//! `emit_6010` supplies force 10 and lifetimes of 1.5 seconds or zero. The
//! inherited `component_weapon_projectile._bullet_shoot` converts force 10 to
//! native speed 100 scene units/s. The skill aim distance of 50 cells is a
//! separate 500-unit targeting value, not a flight-range limit. In the archived
//! editor session 52 descending intervals match gravity 300 followed by
//! velocity retention 1 - 0.2/30. Zero lifetime still uses the private
//! convention of no automatic expiry.
//!
//! Motion and segment/ground queries reuse `MunitionEngine` and `SceneSweep`.
//! A caller supplies the actual muzzle, aim, and shared scene, with the firing
//! tank excluded from its scene queries. Only an upward-facing world contact
//! places a mine. Other contacts, expiry, and bounds exits do not invent a
//! landing. The engine's internal zero-damage explosion event is not exposed.

use std::fmt;
use std::time::Duration;

use crate::munitions::{
    MunitionEngine, MunitionError, MunitionEvent, MunitionId, MunitionKind, MunitionOrigin,
    MunitionSpec, OutOfRange, SceneSweep, SweepTarget, Vec3,
};

/// `block_type` is the installed physical block, not its aliased weapon row.
pub(crate) fn mine_placement_spec(block_type: u32) -> Option<MunitionSpec> {
    let lifetime = match block_type {
        6010 | 6011 | 6012 => 1.5,
        1006010 | 1006011 => 0.0,
        _ => return None,
    };
    Some(MunitionSpec {
        kind: MunitionKind::MortarArc,
        speed: 100.0,
        gravity: 300.0,
        drag: 0.2,
        lifetime,
        // Stop on other vehicles regardless of team; no damage is applied.
        friendly_fire: true,
        ..MunitionSpec::NONE
    })
}

#[derive(Debug, PartialEq)]
pub(crate) enum MinePlacementError {
    UnsupportedBlock(u32),
    Munition(MunitionError),
}

impl fmt::Display for MinePlacementError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedBlock(block) => write!(formatter, "unsupported minelayer {block}"),
            Self::Munition(error) => write!(formatter, "mine flight: {error}"),
        }
    }
}

impl std::error::Error for MinePlacementError {}

impl From<MunitionError> for MinePlacementError {
    fn from(error: MunitionError) -> Self {
        Self::Munition(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MinePlacementEnd {
    Landed {
        position: Vec3,
        normal: Option<Vec3>,
    },
    Blocked {
        position: Vec3,
        normal: Vec3,
        target: Option<SweepTarget>,
    },
    Expired {
        position: Vec3,
    },
    OutOfRange {
        position: Vec3,
        reason: OutOfRange,
    },
}

impl MinePlacementEnd {
    fn position(self) -> Vec3 {
        match self {
            Self::Landed { position, .. }
            | Self::Blocked { position, .. }
            | Self::Expired { position }
            | Self::OutOfRange { position, .. } => position,
        }
    }
}

pub(crate) struct MinePlacementTick {
    pub position: Vec3,
    pub velocity: Vec3,
    pub finished: bool,
    /// Emitted once, on the step that ends flight.
    pub end: Option<MinePlacementEnd>,
}

pub(crate) struct MinePlacement {
    engine: MunitionEngine,
    id: MunitionId,
    position: Vec3,
    remaining_lifetime: Option<Duration>,
    finished: bool,
}

impl MinePlacement {
    /// Start from the admitted emitter's actual muzzle and direction.
    pub(crate) fn new(
        block_type: u32,
        origin: MunitionOrigin,
        position: Vec3,
        direction: Vec3,
    ) -> Result<Self, MinePlacementError> {
        let spec = mine_placement_spec(block_type)
            .ok_or(MinePlacementError::UnsupportedBlock(block_type))?;
        let remaining_lifetime =
            (spec.lifetime > 0.0).then(|| Duration::from_secs_f32(spec.lifetime));
        let mut engine = MunitionEngine::new(crate::arena::BOT_TICK_SECONDS)?;
        let (id, _) = engine.fire(origin, spec, position, direction, None)?;
        Ok(Self {
            engine,
            id,
            position,
            remaining_lifetime,
            finished: false,
        })
    }

    /// Advance using the caller's shared scene; no room state is mutated.
    pub(crate) fn advance(
        &mut self,
        elapsed: Duration,
        scene: &dyn SceneSweep,
    ) -> MinePlacementTick {
        if self.finished {
            return MinePlacementTick {
                position: self.position,
                velocity: [0.0; 3],
                finished: true,
                end: None,
            };
        }
        let advance_by = self
            .remaining_lifetime
            .map_or(elapsed, |remaining| remaining.min(elapsed));
        self.remaining_lifetime = self
            .remaining_lifetime
            .map(|remaining| remaining.saturating_sub(advance_by));
        let mut end = None;
        for event in self.engine.advance(advance_by.as_secs_f32(), scene) {
            end = match event {
                MunitionEvent::Collision {
                    point,
                    normal,
                    target,
                    ..
                } if target.is_none() && normal[1] > 0.0 => Some(MinePlacementEnd::Landed {
                    position: point,
                    normal: Some(normal),
                }),
                MunitionEvent::Collision {
                    point,
                    normal,
                    target,
                    ..
                } => Some(MinePlacementEnd::Blocked {
                    position: point,
                    normal,
                    target,
                }),
                MunitionEvent::Landed { point, .. } => Some(MinePlacementEnd::Landed {
                    position: point,
                    normal: None,
                }),
                MunitionEvent::Expired { point, .. } => {
                    Some(MinePlacementEnd::Expired { position: point })
                }
                MunitionEvent::OutOfRange { point, reason, .. } => {
                    Some(MinePlacementEnd::OutOfRange {
                        position: point,
                        reason,
                    })
                }
                _ => None,
            };
            if end.is_some() {
                break;
            }
        }
        let mut velocity = [0.0; 3];
        if end.is_none() {
            let snapshot = self
                .engine
                .snapshots()
                .find(|snapshot| snapshot.id == self.id)
                .expect("a nonterminal mine placement remains live");
            self.position = snapshot.position;
            if self.remaining_lifetime == Some(Duration::ZERO) {
                end = Some(MinePlacementEnd::Expired {
                    position: self.position,
                });
            } else {
                velocity = snapshot.velocity;
            }
        }
        if let Some(terminal) = end {
            self.position = terminal.position();
            self.finished = true;
        }
        MinePlacementTick {
            position: self.position,
            velocity,
            finished: self.finished,
            end,
        }
    }
}


