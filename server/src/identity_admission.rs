//! Admission rules shared by authentication and game connections.

use std::collections::BTreeSet;

use crate::players::{PlayerId, PlayerStore, PlayerStoreError};
use crate::server_rules::Rules;

use super::IdentityError;

const MAINTENANCE_FALLBACK: &str = "服务器维护中，请稍后再试";
const ACCOUNT_DISABLED: &str = "账号登录已关闭";
const PAIRED_DISABLED: &str = "配对登录已关闭";
const GUEST_DISABLED: &str = "访客登录已关闭";
const WHITELIST_DENIED: &str = "当前仅允许白名单玩家登录";
const CAPACITY_FULL: &str = "服务器在线人数已满";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AccessKind {
    Account,
    Paired,
    Guest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attempt {
    Registration,
    Authentication,
    Connection,
}

/// Distinct connected players determine capacity. A player who already owns a
/// session may still authenticate or reconnect as themselves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PlayerPresence {
    active: BTreeSet<i64>,
    returning: BTreeSet<i64>,
}

impl PlayerPresence {
    pub(super) fn from_sessions<I>(sessions: I) -> Self
    where
        I: IntoIterator<Item = (i64, bool)>,
    {
        let mut presence = Self::default();
        for (player, connected) in sessions {
            presence.returning.insert(player);
            if connected {
                presence.active.insert(player);
            }
        }
        presence
    }
}

#[derive(Debug)]
struct Policy {
    maintenance_mode: bool,
    maintenance_message: String,
    max_players: usize,
    account_login: bool,
    paired_login: bool,
    guest_login: bool,
    whitelist_enabled: bool,
    whitelist: BTreeSet<i64>,
}

impl From<Rules> for Policy {
    fn from(rules: Rules) -> Self {
        Self {
            maintenance_mode: rules.maintenance_mode,
            maintenance_message: rules.maintenance_message,
            max_players: rules.max_players,
            account_login: rules.account_login,
            paired_login: rules.paired_login,
            guest_login: rules.guest_login,
            whitelist_enabled: rules.whitelist_enabled,
            whitelist: rules.whitelist.into_iter().collect(),
        }
    }
}

impl Policy {
    fn maintenance_text(&self) -> String {
        if self.maintenance_message.trim().is_empty() {
            MAINTENANCE_FALLBACK.to_owned()
        } else {
            self.maintenance_message.clone()
        }
    }

    fn access_allowed(&self, access: AccessKind) -> bool {
        match access {
            AccessKind::Account => self.account_login,
            AccessKind::Paired => self.paired_login,
            AccessKind::Guest => self.guest_login,
        }
    }

    fn disabled_message(access: AccessKind) -> &'static str {
        match access {
            AccessKind::Account => ACCOUNT_DISABLED,
            AccessKind::Paired => PAIRED_DISABLED,
            AccessKind::Guest => GUEST_DISABLED,
        }
    }
}

pub(super) struct Admission {
    policy: Policy,
    presence: PlayerPresence,
}

impl Admission {
    pub(super) fn read(
        store: &mut PlayerStore,
        presence: PlayerPresence,
    ) -> Result<Self, IdentityError> {
        let rules = Rules::read(store.embedded_admin_connection())
            .map_err(|error| IdentityError::Store(PlayerStoreError::Storage(error)))?;
        Ok(Self {
            policy: Policy::from(rules),
            presence,
        })
    }

    pub(super) fn authorize(
        &self,
        access: AccessKind,
        attempt: Attempt,
        player: Option<PlayerId>,
    ) -> Result<(), IdentityError> {
        if self.policy.maintenance_mode {
            return Err(IdentityError::Admission(self.policy.maintenance_text()));
        }
        if !self.policy.access_allowed(access) {
            return Err(IdentityError::Admission(
                Policy::disabled_message(access).to_owned(),
            ));
        }
        if self.policy.whitelist_enabled {
            if attempt == Attempt::Registration || access == AccessKind::Guest {
                return Err(IdentityError::Admission(WHITELIST_DENIED.to_owned()));
            }
            match player {
                Some(player) if self.policy.whitelist.contains(&player.get()) => {}
                // Account login resolves the real player id after credential verification.
                None if attempt == Attempt::Authentication => {}
                _ => return Err(IdentityError::Admission(WHITELIST_DENIED.to_owned())),
            }
        }
        if self.policy.max_players > 0 {
            let has_room = match player.map(PlayerId::get) {
                Some(id) => {
                    self.presence.active.contains(&id)
                        || self.presence.returning.contains(&id)
                        || self.presence.active.len() < self.policy.max_players
                }
                // Account login is checked again with its real player id.
                None if attempt == Attempt::Authentication => true,
                None => self.presence.active.len() < self.policy.max_players,
            };
            if !has_room {
                return Err(IdentityError::Admission(CAPACITY_FULL.to_owned()));
            }
        }
        Ok(())
    }
}

/// Temporary guests have a real `players` row but remain a separate login kind.
pub(super) fn is_temporary_guest(
    store: &mut PlayerStore,
    player: PlayerId,
) -> Result<bool, IdentityError> {
    let exists: i64 = store
        .embedded_admin_connection()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM online_guest_roles WHERE player_id = ?1)",
            [player.get()],
            |row| row.get(0),
        )
        .map_err(|error| IdentityError::Store(PlayerStoreError::Storage(error)))?;
    Ok(exists != 0)
}


