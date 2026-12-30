//! Read one enabled local player's currently equipped public profile.

use super::{
    ClearFrame, GameSession, IdentityCore, IdentityError, PlayerId, PlayerStoreError, Reader,
    encoded_response, fields, response,
};
use crate::catalog::ItemKind;
use crate::social::SocialProfile;
use crate::social_messages;

impl IdentityCore {
    /// Read the equipped appearance used by both the profile page and social sync.
    fn profile_appearance(&self, player: PlayerId) -> Result<(u32, u32, u32), IdentityError> {
        let equipment = self
            .store
            .equipped_items(player)
            .map_err(IdentityError::Store)?;
        let mut avatar = 0;
        let mut frame = 0;
        let mut title = 0;
        for (slot, item) in equipment {
            if slot != 0 {
                continue;
            }
            match item.kind {
                ItemKind::Avatar => avatar = item.type_id,
                ItemKind::AvatarFrame => frame = item.type_id,
                ItemKind::Title => title = item.type_id,
                _ => {}
            }
        }
        Ok((avatar, frame, title))
    }

    pub(super) fn profile_social(&self, player: PlayerId) -> Result<SocialProfile, IdentityError> {
        let entity = self.store.load(player).map_err(IdentityError::Store)?;
        let (avatar, frame, _) = self.profile_appearance(player)?;
        Ok(SocialProfile::new(
            entity.id.get() as u64,
            entity.name,
            avatar,
            frame,
            0,
        ))
    }

    pub(super) fn refresh_social_profile(&mut self, player: PlayerId) -> Result<(), IdentityError> {
        if self.social.is_some() {
            let profile = self.profile_social(player)?;
            if let Some(hub) = self.social.as_mut() {
                hub.refresh_profile(profile).map_err(IdentityError::Social)?;
            }
        }
        Ok(())
    }

    /// Game609 updates the portrait module used by the personal page.
    /// Game1 updates the entity alone and does not update this module.
    pub(super) fn profile_portrait_frame(
        &self,
        player: PlayerId,
    ) -> Result<ClearFrame, IdentityError> {
        let (avatar, frame, _) = self.profile_appearance(player)?;
        // The portrait module ignores image 0, so explicitly restore its native
        // defaults when this account has no equipped item.
        let avatar = if avatar == 0 { 9001 } else { avatar };
        let frame = if frame == 0 { 9002 } else { frame };
        let payload = serde_json::json!({"head_type_id": avatar, "head_frame": frame}).to_string();
        response(
            609,
            fields::encode_string(payload.as_bytes()).map_err(|_| IdentityError::Protocol)?,
        )
    }

    /// Game1619 always changes the authenticated player, never a supplied target.
    pub(super) fn profile_rename(
        &mut self,
        player: PlayerId,
        client_ip: Option<std::net::IpAddr>,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        self.enabled(player)?;
        self.reject_banned(player, client_ip)?;
        let mut input = Reader::new(payload);
        let requested = String::from_utf8(input.string()?).map_err(|_| IdentityError::Protocol)?;
        input.finish()?;
        let current = self.store.load(player).map_err(IdentityError::Store)?;
        // Match the existing local administration name limit.
        if requested.trim().is_empty() || requested.len() > 64 || requested.chars().any(char::is_control) {
            let mut failed = vec![0];
            failed.extend(
                fields::encode_string(current.name.as_bytes()).map_err(|_| IdentityError::Protocol)?,
            );
            return Ok(vec![response(2042, failed)?]);
        }
        self.store
            .rename(player, &requested)
            .map_err(IdentityError::Store)?;
        self.refresh_social_profile(player)?;
        let name =
            fields::encode_string(requested.as_bytes()).map_err(|_| IdentityError::Protocol)?;
        let mut attribute = fields::encode_u64(player.get() as u64);
        attribute.extend(fields::encode_u16(1));
        attribute.extend(&name);
        let mut result = vec![1];
        result.extend(name);
        Ok(vec![response(2, attribute)?, response(2042, result)?])
    }

    pub(super) fn game_player_detail(
        &self,
        game: &GameSession,
        payload: &[u8],
    ) -> Result<Vec<ClearFrame>, IdentityError> {
        // The normal session check is periodic; this lookup must not expose a
        // profile after the requesting account has been disabled.
        self.enabled(game.player)?;
        self.reject_banned(game.player, game.client_ip)?;
        let guid = social_messages::decode_guid(payload).map_err(|_| IdentityError::Protocol)?;
        let target = match i64::try_from(guid) {
            Ok(id) if id > 0 => PlayerId::from_i64(id),
            _ => return Ok(Vec::new()),
        };
        let player = match self.store.load(target) {
            Ok(player) if player.enabled => player,
            Ok(_) | Err(PlayerStoreError::NotFound) => return Ok(Vec::new()),
            Err(error) => return Err(IdentityError::Store(error)),
        };
        let (avatar, frame, title) = self.profile_appearance(target)?;
        let created = self.store.profile_creation_time(target).map_err(IdentityError::Store)?;
        let mut profile = serde_json::json!({
            "guid": guid,
            "name": player.name,
            "head_type_id": avatar,
            "head_frame": frame,
            "title_id": title,
            "labels": [],
            "birthday": "",
            "channel": "local",
            "create_time": created,
        });
        if let Some(social) = self.social.as_ref() {
            profile["state"] = serde_json::json!(if social.is_online(guid) {
                social_messages::PLAYER_STATE_ONLINE
            } else {
                social_messages::PLAYER_STATE_OFFLINE
            });
        }
        // The 2026-12-14 capture set pairs Game1605 with Game608 by GUID.
        let body = social_messages::encode_relation_player_detail(&profile.to_string())
            .map_err(|_| IdentityError::Protocol)?;
        Ok(vec![encoded_response(body)])
    }
}
