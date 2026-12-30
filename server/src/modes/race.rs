//! Race family.
//!
//! The native race constants come from `info_gameplay_race_const`: a three
//! second countdown, a 7200 second limit and the finish-line height. Player
//! circuits supply their own ordered checkpoint items and start/final blocks.
//! The three-gate layout retained for the built-in 1001 room is explicitly a
//! private-server fallback, not recovered original track data.

use super::machine::ModeStateMachine;
use super::machine::{self, BLUE_TEAM, RED_TEAM, inside_radius, score_frame};
use super::{ModeError, ParticipantView};
use crate::arena_infinite::{ArenaFrame, ArenaPhase, ArenaTick, DamageSource};
use crate::arena_messages;
use crate::identity::modes::registry::ModeRule;
use crate::party::{CircuitBlock, PartyItem, PartyRecord};
use std::collections::BTreeMap;

pub const RACE_LAST_TIME_SECONDS: f64 = 7200.0;
pub const RACE_COUNT_DOWN_SECONDS: f64 = 3.0;
pub const RACE_FINISHLINE_Z_SIZE: f32 = 10.0;
pub const RACE_FINISHLINE_Y_SIZE: f32 = 60.0;
pub const RACE_CHECKPOINT_COUNT: usize = 3;
pub const RACE_CHECKPOINT_SPACING: f32 = 400.0;
pub const RACE_CHECKPOINT_RADIUS: f32 = 60.0;
pub const RACE_RESPAWN_SECONDS: f32 = 3.0;
pub const RACE_LAPS_SETTING: &str = "race_laps";
pub const RACE_ARMED_SETTING: &str = "race_armed";
pub const RACE_CIRCUIT_SETTING: &str = "race_circuit_id";
pub const RACE_CUSTOM_MATCH_TYPE: u16 = 1004;
pub const RACE_LAPS_CHOICES: [u8; 4] = [1, 2, 3, 5];

const CIRCUIT_BLOCK_SIZE: [f32; 3] = [20.0, 6.0, 20.0];
const MAX_FINISH_SEGMENT: f32 = 300.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RaceCheckpoint {
    pub guid: u64,
    pub position: [f32; 3],
    pub radius: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RaceFinishLine {
    center: [f32; 3],
    normal: [f32; 3],
    half_width: f32,
    half_height: f32,
}

#[derive(Clone, Debug)]
pub struct RaceSetup {
    pub laps: u8,
    pub armed: bool,
    pub circuit: Option<PartyRecord>,
}

impl RaceSetup {
    pub fn from_room_settings(
        match_type: u16,
        settings: &[(String, String)],
        circuit: Option<PartyRecord>,
    ) -> Result<Self, &'static str> {
        let laps = setting_value(settings, RACE_LAPS_SETTING)
            .and_then(|value| value.parse::<u8>().ok())
            .filter(|laps| RACE_LAPS_CHOICES.contains(laps))
            .unwrap_or(1);
        let default_armed = match_type != RACE_CUSTOM_MATCH_TYPE;
        let armed = setting_value(settings, RACE_ARMED_SETTING)
            .map(|value| matches!(value, "1" | "true" | "armed"))
            .unwrap_or(default_armed);
        if let Some(record) = circuit.as_ref() {
            validate_circuit(record)?;
        }
        Ok(Self {
            laps,
            armed,
            circuit,
        })
    }
}

/// A player-authored circuit is usable only when it has ordered checkpoint
/// items and either a native start or final block.
pub fn validate_circuit(record: &PartyRecord) -> Result<(), &'static str> {
    if !record.items.iter().any(is_checkpoint_item) {
        return Err("赛道至少需要一个检查点");
    }
    if !record
        .blocks
        .iter()
        .any(|block| matches!(block.type_id, 1 | 2))
    {
        return Err("赛道缺少起点或终点");
    }
    Ok(())
}

pub fn setting_value<'a>(settings: &'a [(String, String)], key: &str) -> Option<&'a str> {
    settings
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn default_setting(settings: &mut Vec<(String, String)>, key: &str, value: &str) {
    if !settings.iter().any(|(name, _)| name == key) {
        settings.push((key.to_owned(), value.to_owned()));
    }
}

/// Validate and normalize only the race namespace. Password and chat keys are
/// deliberately untouched so their independent room work stays isolated.
pub fn normalize_room_settings(
    match_type: u16,
    settings: &mut Vec<(String, String)>,
) -> Result<(), &'static str> {
    if match_type != RACE_CUSTOM_MATCH_TYPE {
        return Ok(());
    }
    if let Some(value) = setting_value(settings, RACE_LAPS_SETTING) {
        let laps = value.parse::<u8>().map_err(|_| "圈数无效")?;
        if !RACE_LAPS_CHOICES.contains(&laps) {
            return Err("圈数只能是 1、2、3 或 5");
        }
    }
    if let Some(value) = setting_value(settings, RACE_ARMED_SETTING)
        && !matches!(
            value,
            "0" | "1" | "true" | "false" | "armed" | "pure"
        )
    {
        return Err("竞速模式无效");
    }
    default_setting(settings, RACE_LAPS_SETTING, "1");
    default_setting(settings, RACE_ARMED_SETTING, "0");
    Ok(())
}

pub struct RaceMatch {
    rule: &'static ModeRule,
    phase: ArenaPhase,
    roster: machine::Roster,
    setup_started: bool,
    start_time: f64,
    finish_time: f64,
    race_started_at: f64,
    ended_at: f64,
    anchor: [f32; 3],
    laps: u8,
    armed: bool,
    circuit: Option<PartyRecord>,
    checkpoints: Vec<RaceCheckpoint>,
    finish: Option<RaceFinishLine>,
    progress: BTreeMap<u64, RaceProgress>,
    finishes: Vec<u64>,
}

#[derive(Clone, Debug)]
struct RaceProgress {
    lap: u8,
    checkpoint: usize,
    passed: u32,
    last_position: Option<[f32; 3]>,
    lap_started_at: f64,
    best_lap: Option<f64>,
}

impl Default for RaceProgress {
    fn default() -> Self {
        Self {
            lap: 1,
            checkpoint: 0,
            passed: 0,
            last_position: None,
            lap_started_at: 0.0,
            best_lap: None,
        }
    }
}

impl RaceMatch {
    pub fn new(rule: &'static ModeRule) -> Result<Self, ModeError> {
        Ok(Self {
            rule,
            phase: ArenaPhase::Prepare,
            roster: machine::Roster::new(),
            setup_started: false,
            start_time: 0.0,
            finish_time: 0.0,
            race_started_at: 0.0,
            ended_at: 0.0,
            anchor: [0.0; 3],
            laps: 1,
            armed: true,
            circuit: None,
            checkpoints: Vec::new(),
            finish: None,
            progress: BTreeMap::new(),
            finishes: Vec::new(),
        })
    }

    pub fn configure(&mut self, setup: RaceSetup) {
        if self.setup_started {
            return;
        }
        self.laps = setup.laps;
        self.armed = setup.armed;
        self.circuit = setup.circuit;
        if let Some(record) = self.circuit.as_ref() {
            self.checkpoints = circuit_checkpoints(record);
            self.finish = circuit_finish_line(record);
        }
    }

    pub fn armed(&self) -> bool {
        self.armed
    }

    pub fn lap(&self, guid: u64) -> u8 {
        self.progress.get(&guid).map_or(1, |state| state.lap)
    }

    pub fn current_checkpoint(&self, guid: u64) -> usize {
        self.progress
            .get(&guid)
            .map_or(0, |state| state.checkpoint)
    }

    pub fn checkpoint(&self, index: usize) -> Option<[f32; 3]> {
        self.checkpoints.get(index).map(|point| point.position)
    }

    pub fn finish_line(&self) -> [f32; 3] {
        self.finish.map_or(
            [
                self.anchor[0],
                self.anchor[1],
                self.anchor[2]
                    + RACE_CHECKPOINT_SPACING * (RACE_CHECKPOINT_COUNT as f32 + 1.0),
            ],
            |line| line.center,
        )
    }

    pub fn progress(&self, guid: u64) -> usize {
        self.progress
            .get(&guid)
            .map_or(0, |state| state.passed as usize)
    }

    pub fn finishes(&self) -> &[u64] {
        &self.finishes
    }

    fn show_rank(&self) -> ArenaFrame {
        let leader = self
            .progress
            .values()
            .map(|state| state.passed)
            .max()
            .unwrap_or_default();
        score_frame(&[(BLUE_TEAM, leader), (RED_TEAM, 0)])
    }

    fn ensure_fallback_track(&mut self) {
        if !self.checkpoints.is_empty() || self.circuit.is_some() {
            return;
        }
        self.checkpoints = (0..RACE_CHECKPOINT_COUNT)
            .map(|index| RaceCheckpoint {
                guid: 0,
                position: [
                    self.anchor[0],
                    self.anchor[1],
                    self.anchor[2] + RACE_CHECKPOINT_SPACING * (index as f32 + 1.0),
                ],
                radius: RACE_CHECKPOINT_RADIUS,
            })
            .collect();
        let center = [
            self.anchor[0],
            self.anchor[1],
            self.anchor[2] + RACE_CHECKPOINT_SPACING * (RACE_CHECKPOINT_COUNT as f32 + 1.0),
        ];
        self.finish = Some(RaceFinishLine {
            center,
            normal: [0.0, 0.0, 1.0],
            half_width: RACE_CHECKPOINT_RADIUS,
            half_height: RACE_FINISHLINE_Y_SIZE * 0.5,
        });
    }

    fn map_frame(&self, to: Option<u64>) -> Option<ArenaFrame> {
        let record = self.circuit.as_ref()?;
        let body = arena_messages::encode_race_map_info(
            record,
            self.laps,
            record.blocks.iter().any(|block| block.type_id == 2),
        )
        .ok()?;
        Some(ArenaFrame { to, body })
    }

    fn turns_time_frame(&self, guid: u64, recover: bool) -> ArenaFrame {
        let state = self.progress.get(&guid);
        let best = state.and_then(|state| state.best_lap).unwrap_or_default();
        ArenaFrame {
            to: Some(guid),
            body: arena_messages::encode_race_turns_time(
                state.map_or(self.start_time, |state| state.lap_started_at),
                best,
                state.map_or(1, |state| state.lap),
                recover,
            ),
        }
    }

    fn checkpoint_rank_frame(&self, guid: u64) -> ArenaFrame {
        let state = self.progress.get(&guid);
        ArenaFrame {
            to: None,
            body: arena_messages::encode_race_checkpoint_rank(
                guid,
                state.map_or(0, |state| state.passed.min(u32::from(u8::MAX)) as u8),
                state.map_or(0, |state| state.checkpoint.min(usize::from(u8::MAX)) as u8),
                "[]",
            ),
        }
    }

    fn checkpoint_status_frame(&self, guid: u64) -> Option<ArenaFrame> {
        if self.checkpoints.iter().all(|checkpoint| checkpoint.guid == 0) {
            return None;
        }
        let passed = self
            .progress
            .get(&guid)
            .map_or(0, |state| state.checkpoint);
        let items: Vec<_> = self
            .checkpoints
            .iter()
            .enumerate()
            .map(|(index, checkpoint)| (checkpoint.guid, u8::from(index < passed)))
            .collect();
        Some(ArenaFrame {
            to: Some(guid),
            body: arena_messages::encode_race_checkpoint_status(
                &items,
                passed.min(usize::from(u8::MAX)) as u8,
            ),
        })
    }

    fn start_running_tick(&mut self, now: f64) -> ArenaTick {
        self.phase = ArenaPhase::Running;
        self.race_started_at = now;
        for state in self.progress.values_mut() {
            state.lap_started_at = now;
        }
        let mut tick = ArenaTick::default();
        tick.frames.push(ArenaFrame {
            to: None,
            body: arena_messages::encode_race_start(self.start_time),
        });
        tick.frames.push(ArenaFrame {
            to: None,
            body: crate::arena_infinite::encode_gameplay_state(
                crate::arena_infinite::GAMEPLAY_START_STATE,
                self.finish_time,
                self.start_time,
            ),
        });
        for guid in self.roster.guids() {
            tick.frames.push(self.turns_time_frame(guid, false));
        }
        tick.frames.push(self.show_rank());
        tick
    }

    fn update_last_position(&mut self, guid: u64, position: [f32; 3]) -> Option<[f32; 3]> {
        self.progress
            .entry(guid)
            .or_default()
            .last_position
            .replace(position)
    }

    fn pass_next_checkpoint(
        &mut self,
        guid: u64,
        previous: Option<[f32; 3]>,
        current: [f32; 3],
        now: f64,
    ) -> ArenaTick {
        let Some(state) = self.progress.get(&guid) else {
            return ArenaTick::default();
        };
        let index = state.checkpoint;
        let Some(checkpoint) = self.checkpoints.get(index).copied() else {
            return ArenaTick::default();
        };
        let inside = previous.is_some_and(|previous| {
            segment_distance_squared(previous, current, checkpoint.position)
                <= checkpoint.radius * checkpoint.radius
        }) || inside_radius(current, checkpoint.position, checkpoint.radius);
        if inside {
            self.record_checkpoint(guid, index, now)
        } else {
            ArenaTick::default()
        }
    }

    fn crossed_finish(&self, previous: [f32; 3], current: [f32; 3]) -> bool {
        let Some(line) = self.finish else {
            return false;
        };
        let movement = subtract(current, previous);
        if movement[0] * movement[0] + movement[2] * movement[2]
            > MAX_FINISH_SEGMENT * MAX_FINISH_SEGMENT
        {
            return false;
        }
        let before = dot(subtract(previous, line.center), line.normal);
        let after = dot(subtract(current, line.center), line.normal);
        if before >= 0.0 || after < 0.0 {
            return false;
        }
        let midpoint = scale(add(previous, current), 0.5);
        let offset = subtract(midpoint, line.center);
        let forward = dot(offset, line.normal);
        let lateral = subtract(offset, scale(line.normal, forward));
        let lateral_squared = lateral[0] * lateral[0] + lateral[2] * lateral[2];
        lateral_squared <= line.half_width * line.half_width
            && (midpoint[1] - line.center[1]).abs() <= line.half_height
    }

    fn complete_lap(
        &mut self,
        guid: u64,
        previous: [f32; 3],
        current: [f32; 3],
        now: f64,
    ) -> ArenaTick {
        if !self.crossed_finish(previous, current) {
            return ArenaTick::default();
        }
        let Some(state) = self.progress.get_mut(&guid) else {
            return ArenaTick::default();
        };
        if state.checkpoint < self.checkpoints.len() {
            return ArenaTick::default();
        }
        let lap_seconds = (now - state.lap_started_at).max(0.0);
        state.best_lap = Some(
            state
                .best_lap
                .map_or(lap_seconds, |best| best.min(lap_seconds)),
        );
        if state.lap >= self.laps {
            return self.record_finish(guid, now);
        }
        state.lap = state.lap.saturating_add(1);
        state.checkpoint = 0;
        state.lap_started_at = now;
        let mut tick = ArenaTick::default();
        tick.frames.push(self.turns_time_frame(guid, false));
        if let Some(status) = self.checkpoint_status_frame(guid) {
            tick.frames.push(status);
        }
        tick.frames.push(self.show_rank());
        tick
    }

    fn record_finish(&mut self, guid: u64, now: f64) -> ArenaTick {
        let mut tick = ArenaTick::default();
        if self.phase != ArenaPhase::Running
            || self.current_checkpoint(guid) < self.checkpoints.len()
            || self.finishes.contains(&guid)
        {
            return tick;
        }
        self.finishes.push(guid);
        let elapsed = (now - self.race_started_at).max(0.0);
        let rank_info = serde_json::json!({
            "extra_data": serde_json::from_str::<serde_json::Value>(&self.rank_json())
                .unwrap_or_else(|_| serde_json::Value::Array(Vec::new())),
        })
        .to_string();
        for member in self.roster.guids() {
            tick.frames.push(ArenaFrame {
                to: Some(member),
                body: arena_messages::encode_race_turns_rank(
                    member,
                    self.progress(member).min(usize::from(u8::MAX)) as u8,
                    if member == guid { elapsed } else { 0.0 },
                    member == guid,
                    &rank_info,
                ),
            });
        }
        tick.frames.push(self.show_rank());
        let settled = self.settle(now);
        tick.frames.extend(settled.frames);
        tick.ended = true;
        tick
    }
}

impl machine::ModeStateMachine for RaceMatch {
    fn rule(&self) -> &'static ModeRule {
        self.rule
    }

    fn phase(&self) -> ArenaPhase {
        self.phase
    }

    fn roster(&self) -> &machine::Roster {
        &self.roster
    }

    fn configure_race(&mut self, setup: RaceSetup) {
        self.configure(setup);
    }

    fn join(&mut self, guid: u64) -> u8 {
        let state = self.progress.entry(guid).or_default();
        if self.phase == ArenaPhase::Running && state.lap_started_at <= 0.0 {
            state.lap_started_at = self.race_started_at;
        }
        self.roster.join_alternating(guid)
    }

    fn leave(&mut self, guid: u64) {
        if let Some(state) = self.progress.get_mut(&guid) {
            state.last_position = None;
        }
        self.roster.leave(guid);
        // Rollback/reconnect within the room grace uses the same guid. Keep
        // its lap and checkpoint state until the match actually settles.
    }

    fn has_started(&self) -> bool {
        self.setup_started
    }

    fn start(&mut self, now: f64, anchor: [f32; 3]) -> ArenaTick {
        if self.setup_started {
            return ArenaTick::default();
        }
        self.setup_started = true;
        self.phase = ArenaPhase::Prepare;
        self.anchor = anchor;
        self.ensure_fallback_track();
        self.start_time = now + RACE_COUNT_DOWN_SECONDS;
        self.finish_time = self.start_time + RACE_LAST_TIME_SECONDS;
        let mut tick = ArenaTick::default();
        if let Some(map) = self.map_frame(None) {
            tick.frames.push(map);
        }
        for guid in self.roster.guids() {
            if let Some(status) = self.checkpoint_status_frame(guid) {
                tick.frames.push(status);
            }
        }
        tick.frames.push(ArenaFrame {
            to: None,
            body: arena_messages::encode_race_prepare_countdown(),
        });
        tick.frames.push(ArenaFrame {
            to: None,
            body: crate::arena_infinite::encode_gameplay_state(1, self.start_time, now),
        });
        tick.frames.push(self.show_rank());
        tick
    }

    fn rejoin(&mut self, guid: u64, _anchor: [f32; 3]) -> ArenaTick {
        if !self.setup_started {
            return ArenaTick::default();
        }
        let mut tick = ArenaTick::default();
        if let Some(map) = self.map_frame(Some(guid)) {
            tick.frames.push(map);
        }
        if let Some(status) = self.checkpoint_status_frame(guid) {
            tick.frames.push(status);
        }
        match self.phase {
            ArenaPhase::Prepare => {
                tick.frames.push(ArenaFrame {
                    to: Some(guid),
                    body: arena_messages::encode_race_prepare_countdown(),
                });
                tick.frames.push(ArenaFrame {
                    to: Some(guid),
                    body: crate::arena_infinite::encode_gameplay_state(
                        1,
                        self.start_time,
                        self.start_time - RACE_COUNT_DOWN_SECONDS,
                    ),
                });
            }
            ArenaPhase::Running => {
                tick.frames.push(ArenaFrame {
                    to: Some(guid),
                    body: arena_messages::encode_race_start(self.start_time),
                });
                tick.frames.push(ArenaFrame {
                    to: Some(guid),
                    body: crate::arena_infinite::encode_gameplay_state(
                        crate::arena_infinite::GAMEPLAY_START_STATE,
                        self.finish_time,
                        self.start_time,
                    ),
                });
                tick.frames.push(self.turns_time_frame(guid, true));
                tick.frames.push(self.checkpoint_rank_frame(guid));
            }
            ArenaPhase::Ended => {
                if self.finishes.contains(&guid) {
                    tick.frames.push(ArenaFrame {
                        to: Some(guid),
                        body: arena_messages::encode_race_all_time(
                            (self.ended_at - self.race_started_at).max(0.0),
                        ),
                    });
                }
            }
        }
        tick.frames.push(self.show_rank());
        tick
    }

    fn tick(&mut self, now: f64, participants: &[ParticipantView]) -> ArenaTick {
        if !self.setup_started || self.phase == ArenaPhase::Ended {
            return ArenaTick::default();
        }
        if self.phase == ArenaPhase::Prepare {
            if now < self.start_time {
                return ArenaTick::default();
            }
            return self.start_running_tick(now);
        }
        let mut tick = machine::revive_due_tick(&mut self.roster, now);
        for participant in participants {
            if !participant.entered || !participant.alive || !self.roster.is_alive(participant.guid)
            {
                continue;
            }
            let previous = self.update_last_position(participant.guid, participant.position);
            let mut passed =
                self.pass_next_checkpoint(participant.guid, previous, participant.position, now);
            tick.frames.append(&mut passed.frames);
            if self.current_checkpoint(participant.guid) >= self.checkpoints.len()
                && let Some(previous) = previous
            {
                let mut completed =
                    self.complete_lap(participant.guid, previous, participant.position, now);
                tick.frames.append(&mut completed.frames);
                tick.ended |= completed.ended;
                if self.phase == ArenaPhase::Ended {
                    return tick;
                }
            }
        }
        if now >= self.finish_time {
            let settled = self.settle(now);
            tick.frames.extend(settled.frames);
            tick.ended = true;
        }
        tick
    }

    fn record_death(
        &mut self,
        victim: u64,
        killer: u64,
        source: DamageSource,
        now: f64,
    ) -> ArenaTick {
        let mut tick = ArenaTick::default();
        if self.phase != ArenaPhase::Running {
            return tick;
        }
        if let Some(state) = self.progress.get_mut(&victim) {
            state.last_position = None;
        }
        if !self.roster.mark_dead(victim, now, RACE_RESPAWN_SECONDS) {
            return tick;
        }
        self.roster.record_kill(killer, victim);
        tick.frames.extend(machine::death_frames(
            &self.roster,
            victim,
            source,
            RACE_RESPAWN_SECONDS,
        ));
        tick
    }

    fn settle(&mut self, now: f64) -> ArenaTick {
        if self.phase == ArenaPhase::Ended {
            return ArenaTick::default();
        }
        self.phase = ArenaPhase::Ended;
        self.ended_at = now;
        let rank = self.rank_json();
        machine::settle_tick(
            self.rule,
            now,
            self.start_time,
            self.finish_time,
            &rank,
            &self.roster.guids(),
        )
    }

    fn weapons_allowed(&self) -> bool {
        self.phase == ArenaPhase::Running && self.armed
    }

    fn broadcast_frames(&self) -> Vec<ArenaFrame> {
        vec![self.show_rank()]
    }

    fn rank_json(&self) -> String {
        let mut rows: Vec<_> = self
            .roster
            .guids()
            .into_iter()
            .map(|guid| {
                let finish_rank = self
                    .finishes
                    .iter()
                    .position(|finished| *finished == guid)
                    .map(|rank| rank + 1);
                let state = self.progress.get(&guid).cloned().unwrap_or_default();
                (guid, finish_rank, state)
            })
            .collect();
        rows.sort_by(|left, right| {
            left.1
                .unwrap_or(usize::MAX)
                .cmp(&right.1.unwrap_or(usize::MAX))
                .then(right.2.passed.cmp(&left.2.passed))
                .then(right.2.lap.cmp(&left.2.lap))
                .then(right.2.checkpoint.cmp(&left.2.checkpoint))
                .then(left.0.cmp(&right.0))
        });
        let rows: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(index, (guid, finish_rank, state))| {
                serde_json::json!({
                    "team_id": self.roster.team(guid).unwrap_or(0),
                    "team_leader": guid,
                    "rank": index + 1,
                    "finish_rank": finish_rank,
                    "guids": [guid],
                    "checkpoint": state.checkpoint,
                    "lap": state.lap,
                    "total_laps": self.laps,
                    "score": state.passed,
                    "progress": state.passed,
                    "extra_data": "{}",
                })
            })
            .collect();
        serde_json::Value::Array(rows).to_string()
    }
}

impl RaceMatch {
    pub fn record_checkpoint(&mut self, guid: u64, index: usize, _now: f64) -> ArenaTick {
        let mut tick = ArenaTick::default();
        if self.phase != ArenaPhase::Running || !self.roster.contains(guid) {
            return tick;
        }
        let Some(state) = self.progress.get_mut(&guid) else {
            return tick;
        };
        if index != state.checkpoint || index >= self.checkpoints.len() {
            return tick;
        }
        state.checkpoint += 1;
        state.passed = state.passed.saturating_add(1);
        if let Some(status) = self.checkpoint_status_frame(guid) {
            tick.frames.push(status);
        }
        tick.frames.push(self.checkpoint_rank_frame(guid));
        tick.frames.push(self.show_rank());
        tick
    }

    pub fn record_finish_event(&mut self, guid: u64, now: f64) -> ArenaTick {
        self.record_finish(guid, now)
    }
}

fn is_checkpoint_item(item: &PartyItem) -> bool {
    matches!(item.type_id, 1001..=1004)
}

fn circuit_checkpoints(record: &PartyRecord) -> Vec<RaceCheckpoint> {
    record
        .items
        .iter()
        .filter(|item| is_checkpoint_item(item))
        .map(|item| RaceCheckpoint {
            guid: item.guid,
            position: item.pos,
            // The archived tables do not expose a per-item trigger radius.
            // These values are the private-server approximation by item type.
            radius: match item.type_id {
                1001 => 45.0,
                1002 => 55.0,
                _ => RACE_CHECKPOINT_RADIUS,
            },
        })
        .collect()
}

fn circuit_finish_line(record: &PartyRecord) -> Option<RaceFinishLine> {
    let finish = record.blocks.iter().find(|block| block.type_id == 2);
    let start = record.blocks.iter().find(|block| block.type_id == 1);
    let block = finish.or(start)?;
    let center = circuit_block_center(block);
    let base_normal = rotation_normal(block.rot);
    let checkpoints = circuit_checkpoints(record);
    let normal = checkpoints
        .last()
        .map(|checkpoint| horizontal_normal(subtract(center, checkpoint.position)))
        .filter(|normal| normal != &[0.0; 3])
        .unwrap_or(base_normal);
    let min_x = *block.cells_x.iter().min()?;
    let max_x = *block.cells_x.iter().max()?;
    let min_z = *block.cells_z.iter().min()?;
    let max_z = *block.cells_z.iter().max()?;
    let width_x = (f32::from(max_x.saturating_sub(min_x)).abs() + 1.0) * CIRCUIT_BLOCK_SIZE[0];
    let width_z = (f32::from(max_z.saturating_sub(min_z)).abs() + 1.0) * CIRCUIT_BLOCK_SIZE[2];
    let half_width = if normal[2].abs() > normal[0].abs() {
        width_x * 0.5
    } else {
        width_z * 0.5
    }
    .clamp(RACE_FINISHLINE_Z_SIZE, 500.0);
    Some(RaceFinishLine {
        center,
        normal,
        half_width,
        half_height: RACE_FINISHLINE_Y_SIZE * 0.5,
    })
}

fn circuit_block_center(block: &CircuitBlock) -> [f32; 3] {
    // Persisted editor rows keep `local_pos` in world units and the cell
    // arrays as integer offsets. `info_circuit_scene_cfg.cell_size` supplies
    // the default 20x6x20 unit used for those offsets. This is a row-to-world
    // conversion, not an invented replacement for original track coordinates.
    let count = block
        .cells_x
        .len()
        .min(block.cells_y.len())
        .min(block.cells_z.len());
    if count == 0 {
        return block.local_pos;
    }
    let mut sum = [0.0f32; 3];
    for index in 0..count {
        sum[0] += f32::from(block.cells_x[index]);
        sum[1] += f32::from(block.cells_y[index]);
        sum[2] += f32::from(block.cells_z[index]);
    }
    let divisor = count as f32;
    let cell = [sum[0] / divisor, sum[1] / divisor, sum[2] / divisor];
    let rotated = rotate_cell(cell, block.rot);
    add(
        block.local_pos,
        [
            rotated[0] * CIRCUIT_BLOCK_SIZE[0],
            rotated[1] * CIRCUIT_BLOCK_SIZE[1],
            rotated[2] * CIRCUIT_BLOCK_SIZE[2],
        ],
    )
}

fn rotate_cell(cell: [f32; 3], rot: u8) -> [f32; 3] {
    match rot & 3 {
        0 => cell,
        1 => [cell[2], cell[1], -cell[0]],
        2 => [-cell[0], cell[1], -cell[2]],
        _ => [-cell[2], cell[1], cell[0]],
    }
}

fn rotation_normal(rot: u8) -> [f32; 3] {
    match rot & 3 {
        0 => [0.0, 0.0, 1.0],
        1 => [1.0, 0.0, 0.0],
        2 => [0.0, 0.0, -1.0],
        _ => [-1.0, 0.0, 0.0],
    }
}

fn horizontal_normal(mut value: [f32; 3]) -> [f32; 3] {
    value[1] = 0.0;
    let length = (value[0] * value[0] + value[2] * value[2]).sqrt();
    if length <= f32::EPSILON {
        [0.0; 3]
    } else {
        [value[0] / length, 0.0, value[2] / length]
    }
}

fn add(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [
        left[0] + right[0],
        left[1] + right[1],
        left[2] + right[2],
    ]
}

fn subtract(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [
        left[0] - right[0],
        left[1] - right[1],
        left[2] - right[2],
    ]
}

fn scale(value: [f32; 3], factor: f32) -> [f32; 3] {
    [value[0] * factor, value[1] * factor, value[2] * factor]
}

fn dot(left: [f32; 3], right: [f32; 3]) -> f32 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2]
}

fn segment_distance_squared(start: [f32; 3], end: [f32; 3], point: [f32; 3]) -> f32 {
    let segment = subtract(end, start);
    let length_squared = dot(segment, segment);
    if length_squared <= f32::EPSILON {
        let delta = subtract(point, start);
        return dot(delta, delta);
    }
    let t = (dot(subtract(point, start), segment) / length_squared).clamp(0.0, 1.0);
    let nearest = add(start, scale(segment, t));
    let delta = subtract(point, nearest);
    dot(delta, delta)
}


