//! Room-scoped in-match chat for original channels 5 and 6.
//!
//! Rooms and teams are explicit inputs so this module can be connected to the
//! arena lifecycle without editing the arena implementation. Every delivery is
//! addressed to a player GUID and stays inside the requested room.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::live_snapshot::{ChatEvent, MuteRegistry};
use crate::penalty_gate::{MuteScope, PenaltyGate};
use crate::social::{Outbound, validate_content, validate_language, validate_message_type};
use crate::social_messages::{self as messages, CHANNEL_SCENE, CHANNEL_SCENE_TEAM, CombatChatInfo};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArenaMember {
    pub guid: u64,
    pub name: String,
    pub head_type_id: u32,
    pub head_frame: u32,
    pub team_id: u32,
}

impl ArenaMember {
    pub fn new(
        guid: u64,
        name: impl Into<String>,
        head_type_id: u32,
        head_frame: u32,
        team_id: u32,
    ) -> Self {
        Self {
            guid,
            name: name.into(),
            head_type_id,
            head_frame,
            team_id,
        }
    }
}

#[derive(Default)]
struct Room {
    members: BTreeMap<u64, ArenaMember>,
    blocked: BTreeMap<u64, BTreeSet<u64>>,
    history_subscribers: BTreeSet<u64>,
    history: VecDeque<RoomMessage>,
    restricted_items: BTreeSet<u64>,
}

struct RoomMessage {
    id: String,
    sender: u64,
    content: String,
    recipients: BTreeSet<u64>,
}

#[derive(Default)]
pub struct ArenaChat {
    rooms: BTreeMap<u64, Room>,
    mutes: Option<std::sync::Arc<MuteRegistry>>,
    penalties: Option<std::sync::Arc<PenaltyGate>>,
    chat_events: Vec<ChatEvent>,
    next_message_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArenaChatError {
    Malformed,
    NotInRoom,
    EmptyMessage,
    MessageTooLong,
    InvalidContent,
    /// Remaining mute seconds (`0` for a permanent mute).
    Muted(u32),
}

impl fmt::Display for ArenaChatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Malformed => "malformed or unsupported in-match chat message",
            Self::NotInRoom => "player is not a member of this arena room",
            Self::EmptyMessage => "message has neither text nor a voice key",
            Self::MessageTooLong => "message exceeds the original 60-character limit",
            Self::InvalidContent => "message contains unsupported control data",
            Self::Muted(_) => "player is muted",
        })
    }
}

impl std::error::Error for ArenaChatError {}

impl ArenaChat {
    pub(crate) fn move_room(&mut self, old_id: u64, new_id: u64) {
        if let Some(room) = self.rooms.remove(&old_id) {
            assert!(self.rooms.insert(new_id, room).is_none(), "successor room id already used");
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_mutes(mut self, mutes: std::sync::Arc<MuteRegistry>) -> Self {
        self.mutes = Some(mutes);
        self
    }

    pub fn with_penalties(mut self, penalties: std::sync::Arc<PenaltyGate>) -> Self {
        self.penalties = Some(penalties);
        self
    }

    fn muted_seconds(&self, guid: u64, now_ms: u64) -> Option<u32> {
        if self
            .mutes
            .as_ref()
            .is_some_and(|mutes| mutes.is_muted(guid, "scene", now_ms))
        {
            return Some(0);
        }
        self.penalties.as_ref()?.mute_remaining(
            guid as i64,
            MuteScope::Game,
            (now_ms / 1_000) as i64,
        )
    }

    pub fn drain_chat_events(&mut self) -> Vec<ChatEvent> {
        std::mem::take(&mut self.chat_events)
    }

    pub fn join(&mut self, room_id: u64, member: ArenaMember) {
        self.rooms
            .entry(room_id)
            .or_default()
            .members
            .insert(member.guid, member);
    }

    pub fn leave(&mut self, room_id: u64, guid: u64) {
        self.leave_preserving_items(room_id, guid, false);
    }

    pub(crate) fn leave_preserving_items(&mut self, room_id: u64, guid: u64, preserve: bool) {
        let Some(room) = self.rooms.get_mut(&room_id) else {
            return;
        };
        room.members.remove(&guid);
        room.history_subscribers.remove(&guid);
        room.blocked.remove(&guid);
        for blocked in room.blocked.values_mut() {
            blocked.remove(&guid);
        }
        if room.members.is_empty() && (!preserve || room.restricted_items.is_empty()) {
            self.rooms.remove(&room_id);
        }
    }

    pub(crate) fn forget_room(&mut self, room_id: u64) {
        self.rooms.remove(&room_id);
    }

    pub(crate) fn prune_empty_rooms(&mut self, mut exists: impl FnMut(u64) -> bool) {
        self.rooms.retain(|id, room| !room.members.is_empty() || exists(*id));
    }

    pub fn members(&self, room_id: u64) -> Vec<u64> {
        self.rooms
            .get(&room_id)
            .map(|room| room.members.keys().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn recipient_blocks_sender(&self, room_id: u64, recipient: u64, sender: u64) -> bool {
        self.rooms.get(&room_id)
            .and_then(|room| room.blocked.get(&recipient))
            .is_some_and(|blocked| blocked.contains(&sender))
    }

    pub(crate) fn subscribe_history(&mut self, room_id: u64, guid: u64) {
        if let Some(room) = self.rooms.get_mut(&room_id)
            && room.members.contains_key(&guid)
        {
            room.history_subscribers.insert(guid);
        }
    }

    pub(crate) fn restrict_item(&mut self, room_id: u64, item: u64) -> bool {
        let Some(room) = self.rooms.get_mut(&room_id) else { return false };
        room.restricted_items.insert(item);
        true
    }

    pub(crate) fn is_restricted_item(&self, room_id: u64, item: u64) -> bool {
        self.rooms.get(&room_id).is_some_and(|room| room.restricted_items.contains(&item))
    }

    pub(crate) fn report_message(&self, room_id: u64, reporter: u64, target: u64, id: &str) -> Option<String> {
        self.rooms.get(&room_id)?.history.iter()
            .find(|message| message.id == id && message.sender == target && message.recipients.contains(&reporter))
            .map(|message| message.content.clone())
    }

    pub fn handle(
        &mut self,
        room_id: u64,
        guid: u64,
        message_id: u16,
        payload: &[u8],
        now: u64,
    ) -> Result<Option<Vec<Outbound>>, ArenaChatError> {
        match message_id {
            messages::S_PLAYER_COMBAT_CHAT => self.chat(room_id, guid, payload, now).map(Some),
            messages::S_PLAYER_COMBAT_CHAT_BLOCK => {
                self.block(room_id, guid, payload, true).map(Some)
            }
            messages::S_PLAYER_COMBAT_CHAT_BLOCK_CANCEL => {
                self.block(room_id, guid, payload, false).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn chat(
        &mut self,
        room_id: u64,
        guid: u64,
        payload: &[u8],
        now: u64,
    ) -> Result<Vec<Outbound>, ArenaChatError> {
        let request =
            messages::decode_chat_submission(payload).map_err(|_| ArenaChatError::Malformed)?;
        if request.channel != CHANNEL_SCENE && request.channel != CHANNEL_SCENE_TEAM {
            return Err(ArenaChatError::Malformed);
        }
        validate_language(&request.language).map_err(|_| ArenaChatError::InvalidContent)?;
        validate_message_type(request.msg_type).map_err(|_| ArenaChatError::InvalidContent)?;
        let (msg, voice_key) =
            validate_content(&request.msg, &request.voice_key).map_err(|error| match error {
                crate::social::SocialError::EmptyMessage => ArenaChatError::EmptyMessage,
                crate::social::SocialError::MessageTooLong => ArenaChatError::MessageTooLong,
                _ => ArenaChatError::InvalidContent,
            })?;
        let room = self.rooms.get(&room_id).ok_or(ArenaChatError::NotInRoom)?;
        let sender = room.members.get(&guid).ok_or(ArenaChatError::NotInRoom)?;
        if let Some(seconds) = self.muted_seconds(guid, now) {
            return Err(ArenaChatError::Muted(seconds));
        }
        if msg.starts_with('/') {
            return Self::command(room, sender, request.channel, &request.language, &msg);
        }
        let info = CombatChatInfo {
            channel: u32::from(request.channel),
            language: request.language,
            msg_type: request.msg_type,
            src_id: guid,
            src_name: sender.name.clone(),
            msg,
            voice_key,
            extra_data: request.extra_msg,
        };
        let body = messages::encode_combat_chat(&info).map_err(|_| ArenaChatError::Malformed)?;

        let recipients: Vec<_> = room
            .members
            .values()
            .filter(|member| request.channel == CHANNEL_SCENE || member.team_id == sender.team_id)
            .filter(|member| {
                !room
                    .blocked
                    .get(&member.guid)
                    .is_some_and(|blocked| blocked.contains(&guid))
            })
            .map(|member| member.guid)
            .collect();
        let sender_name = sender.name.clone();
        self.chat_events.push(ChatEvent::new(
            if request.channel == CHANNEL_SCENE_TEAM {
                "scene_team"
            } else {
                "scene"
            },
            Some(room_id),
            guid,
            sender_name.clone(),
            None,
            info.msg.clone(),
            now,
            "public",
        ));
        let mut output: Vec<_> = recipients.iter()
            .map(|recipient| Outbound::new(*recipient, body.clone()))
            .collect();
        self.next_message_id = self.next_message_id.wrapping_add(1);
        let message_id = format!("{now}-{guid}-{}", self.next_message_id);
        let room = self.rooms.get_mut(&room_id).ok_or(ArenaChatError::NotInRoom)?;
        room.history.push_back(RoomMessage {
            id: message_id.clone(), sender: guid, content: info.msg.clone(),
            recipients: recipients.iter().copied().collect(),
        });
        if room.history.len() > 200 { room.history.pop_front(); }
        let event = serde_json::json!({"__astracraft_private__": {
            "event":"online_room_chat", "room_id":room_id.to_string(), "message_id":message_id,
            "from":guid.to_string(), "name":sender_name, "message":info.msg,
            "channel":request.channel,
        }}).to_string();
        let event_body = messages::encode_player_data(&event).map_err(|_| ArenaChatError::Malformed)?;
        for recipient in recipients {
            if room.history_subscribers.contains(&recipient) {
                output.push(Outbound::new(recipient, event_body.clone()));
            }
        }
        Ok(output)
    }

    fn command(
        room: &Room,
        sender: &ArenaMember,
        channel: u8,
        language: &str,
        text: &str,
    ) -> Result<Vec<Outbound>, ArenaChatError> {
        let reply = |message: String, to: u64, name: &str| {
            let info = CombatChatInfo {
                channel: u32::from(channel),
                language: language.to_owned(),
                msg_type: 0,
                src_id: sender.guid,
                src_name: name.to_owned(),
                msg: message,
                voice_key: String::new(),
                extra_data: String::new(),
            };
            messages::encode_combat_chat(&info)
                .map(|body| Outbound::new(to, body))
                .map_err(|_| ArenaChatError::Malformed)
        };
        let mut parts = text.splitn(3, char::is_whitespace);
        let command = parts.next().unwrap_or("");
        if command == "/help" {
            return Ok(vec![reply(
                "命令：/help，/w 名称或#编号 内容。同名时请从成员列表选择。".to_owned(),
                sender.guid,
                "房间服务",
            )?]);
        }
        if command != "/w" {
            return Ok(vec![reply("未知命令，请输入 /help".to_owned(), sender.guid, "房间服务")?]);
        }
        // The chat roster can outlive the connection during reconnect. Use the
        // authenticated room operation, which checks the live session and blocks.
        let _ = room;
        Ok(vec![reply("请使用房间成员面板发送私聊".to_owned(), sender.guid, "房间服务")?])
    }

    fn block(
        &mut self,
        room_id: u64,
        guid: u64,
        payload: &[u8],
        value: bool,
    ) -> Result<Vec<Outbound>, ArenaChatError> {
        let target = messages::decode_guid(payload).map_err(|_| ArenaChatError::Malformed)?;
        let room = self
            .rooms
            .get_mut(&room_id)
            .ok_or(ArenaChatError::NotInRoom)?;
        if !room.members.contains_key(&guid) {
            return Err(ArenaChatError::NotInRoom);
        }
        let blocked = room.blocked.entry(guid).or_default();
        if value {
            blocked.insert(target);
        } else {
            blocked.remove(&target);
        }
        let guids: Vec<_> = blocked.iter().copied().collect();
        Ok(vec![Outbound::new(
            guid,
            messages::encode_combat_chat_block_players(&guids),
        )])
    }
}


