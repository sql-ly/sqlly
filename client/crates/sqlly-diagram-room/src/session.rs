//! Per-session records: identity, role, granted capabilities and connection
//! state. The room derives the principal from the authenticated host
//! context — sessions never assert their own identity (Spec §5).

use sqlly_diagram_model::{ActorId, SessionId};
use sqlly_diagram_protocol::wire;

use crate::config::RoomConfig;
use crate::error::CloseReason;

/// Verified session role from the wire handshake. `Unspecified` normalizes
/// to [`wire::SessionRole::Viewer`] — the safe default.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Role {
    /// Full access.
    Owner,
    /// Administrative access; can submit commands and manage room sessions.
    Admin,
    /// Can submit commands.
    Editor,
    /// Read-only.
    Viewer,
}

impl Role {
    /// Normalize a wire role; the unspecified sentinel is a viewer.
    #[must_use]
    pub const fn from_wire(raw: wire::SessionRole) -> Self {
        match raw {
            wire::SessionRole::Owner => Self::Owner,
            wire::SessionRole::Admin => Self::Admin,
            wire::SessionRole::Editor => Self::Editor,
            wire::SessionRole::Viewer | wire::SessionRole::Unspecified => Self::Viewer,
        }
    }

    /// The wire enum value.
    #[must_use]
    pub const fn to_wire(self) -> wire::SessionRole {
        match self {
            Self::Owner => wire::SessionRole::Owner,
            Self::Admin => wire::SessionRole::Admin,
            Self::Editor => wire::SessionRole::Editor,
            Self::Viewer => wire::SessionRole::Viewer,
        }
    }

    /// True for roles allowed to submit command batches.
    #[must_use]
    pub const fn can_submit(self) -> bool {
        matches!(self, Self::Owner | Self::Admin | Self::Editor)
    }
}

impl From<wire::SessionRole> for Role {
    fn from(value: wire::SessionRole) -> Self {
        Self::from_wire(value)
    }
}

/// Connection lifecycle of one session inside the room.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SessionState {
    /// Open and expected to heartbeat.
    Active,
    /// Closed; the reason is surfaced to the host through
    /// [`crate::Room::session_info`].
    Closed(CloseReason),
}

/// One connected session.
#[derive(Clone, Debug)]
pub struct SessionRecord {
    /// Room-assigned session identity.
    pub id: SessionId,
    /// Verified principal this session acts for.
    pub actor: ActorId,
    /// Display name, length-bounded by the room before broadcast (Spec §7).
    pub display_name: String,
    /// Verified role.
    pub role: Role,
    /// Capability bits granted at open (client ∩ room, known bits only).
    pub capabilities: u64,
    /// Server-assigned presence color, packed `0xRRGGBBAA`.
    pub color: u32,
    /// Last accepted presence sequence; older sequences are stale drops.
    pub presence_sequence: u64,
    /// Connection state.
    pub state: SessionState,
    /// `now_ms` of the last envelope this session sent (any kind counts).
    pub last_seen_ms: u64,
}

impl SessionRecord {
    /// Bound a client-supplied display name to the protocol limit,
    /// truncating on a char boundary (Spec §7: bound name length).
    #[must_use]
    pub fn bound_display_name(name: &str) -> String {
        truncate_utf8(name, sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES)
    }

    /// Bound and disambiguate a display name against currently active names
    /// in the room (Spec §7: disambiguate identical guest names by session).
    ///
    /// When `name` is not already in `active_names`, returns the bounded name
    /// unchanged. Otherwise appends `" (2)"`, `" (3)"`, ... while keeping the
    /// final string within `DISPLAY_NAME_MAX_BYTES` on a valid UTF-8 boundary.
    #[must_use]
    pub fn disambiguate_display_name(
        name: &str,
        active_names: &std::collections::HashSet<&str>,
    ) -> String {
        let base = Self::bound_display_name(name);
        if !active_names.contains(base.as_str()) {
            return base;
        }
        let limit = sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES;
        let mut suffix_num: usize = 2;
        loop {
            let suffix = format!(" ({suffix_num})");
            let max_prefix = limit.saturating_sub(suffix.len());
            let prefix = truncate_utf8(&base, max_prefix);
            let candidate = format!("{prefix}{suffix}");
            if !active_names.contains(candidate.as_str()) {
                return candidate;
            }
            suffix_num += 1;
        }
    }

    /// True when the session has been silent for longer than the heartbeat
    /// timeout.
    #[must_use]
    pub fn is_timed_out(&self, now_ms: u64, config: &RoomConfig) -> bool {
        match self.state {
            SessionState::Active => {
                now_ms.saturating_sub(self.last_seen_ms) > config.heartbeat_timeout_ms
            }
            SessionState::Closed(_) => false,
        }
    }
}

/// Human-readable summary of a session for logs and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfoView {
    /// Session identity.
    pub id: SessionId,
    /// Verified principal.
    pub actor: ActorId,
    /// Bounded display name.
    pub display_name: String,
    /// Verified role.
    pub role: Role,
    /// Granted capability bits.
    pub capabilities: u64,
    /// Presence color.
    pub color: u32,
    /// Connection state.
    pub state: SessionState,
}

impl SessionRecord {
    /// Snapshot the record for the host.
    #[must_use]
    pub fn view(&self) -> SessionInfoView {
        SessionInfoView {
            id: self.id,
            actor: self.actor,
            display_name: self.display_name.clone(),
            role: self.role,
            capabilities: self.capabilities,
            color: self.color,
            state: self.state,
        }
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text[..cut].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn display_names_are_bounded_on_char_boundaries() {
        let long = "x".repeat(sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES + 10);
        let bounded = SessionRecord::bound_display_name(&long);
        assert_eq!(
            bounded.len(),
            sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES
        );

        // Multi-byte characters are cut on a boundary, never mid-codepoint.
        let multibyte = "é".repeat(100);
        let bounded = SessionRecord::bound_display_name(&multibyte);
        assert!(bounded.len() <= sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES);
        assert!(bounded.chars().all(|c| c == 'é'));

        assert_eq!(SessionRecord::bound_display_name("ana"), "ana");
    }

    #[test]
    fn identical_display_names_are_disambiguated_within_byte_limit() {
        let mut active = HashSet::new();
        let first = SessionRecord::disambiguate_display_name("Alex", &active);
        assert_eq!(first, "Alex");
        active.insert("Alex");
        let second = SessionRecord::disambiguate_display_name("Alex", &active);
        assert_eq!(second, "Alex (2)");
        active.insert("Alex (2)");
        let third = SessionRecord::disambiguate_display_name("Alex", &active);
        assert_eq!(third, "Alex (3)");

        let max_len = "a".repeat(sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES);
        let mut active_long = HashSet::new();
        active_long.insert(max_len.as_str());
        let disambiguated = SessionRecord::disambiguate_display_name(&max_len, &active_long);
        assert!(disambiguated.len() <= sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES);
        assert!(disambiguated.ends_with(" (2)"));
    }

    #[test]
    fn roles_normalize_and_gate_submits() {
        assert_eq!(
            Role::from_wire(wire::SessionRole::Unspecified),
            Role::Viewer
        );
        assert_eq!(Role::from_wire(wire::SessionRole::Admin), Role::Admin);
        assert_eq!(Role::Admin.to_wire(), wire::SessionRole::Admin);
        assert!(Role::Owner.can_submit());
        assert!(Role::Admin.can_submit());
        assert!(Role::Editor.can_submit());
        assert!(!Role::Viewer.can_submit());
        assert_eq!(Role::Viewer.to_wire(), wire::SessionRole::Viewer);
    }

    #[test]
    fn timeouts_use_the_configured_window() {
        let config = RoomConfig::default();
        let mut record = SessionRecord {
            id: SessionId::new(uuid::Uuid::nil()),
            actor: ActorId::new(uuid::Uuid::nil()),
            display_name: "a".into(),
            role: Role::Editor,
            capabilities: 0,
            color: 0,
            presence_sequence: 0,
            state: SessionState::Active,
            last_seen_ms: 1_000,
        };
        assert!(!record.is_timed_out(1_000 + config.heartbeat_timeout_ms, &config));
        assert!(record.is_timed_out(1_000 + config.heartbeat_timeout_ms + 1, &config));
        record.state = SessionState::Closed(CloseReason::HostDisconnect);
        assert!(!record.is_timed_out(u64::MAX, &config));
    }
}
