//! Presence registry: live cursors, selections and drag previews per session
//! (Spec §7). Entries expire on TTL; stale sequences are dropped; the room
//! broadcasts accepted updates as enriched `PresenceEvent`s.

use sqlly_diagram_model::SessionId;
use sqlly_diagram_protocol::wire;
use std::collections::HashMap;

/// One session's live presence state.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PresenceEntry {
    /// Display name the room stamps onto broadcasts (bounded at open).
    pub display_name: String,
    /// The last accepted presence sample.
    pub presence: wire::Presence,
    /// `now_ms` of the last accepted sample, for TTL sweeps.
    pub last_update_ms: u64,
}

/// TTL-keyed presence map keyed by session.
#[derive(Debug, Default)]
pub struct PresenceRegistry {
    entries: HashMap<SessionId, PresenceEntry>,
}

impl PresenceRegistry {
    /// Register a session with an empty presence sample.
    pub fn register(&mut self, session: SessionId, display_name: &str, now_ms: u64) {
        self.entries.insert(
            session,
            PresenceEntry {
                display_name: display_name.to_owned(),
                presence: wire::Presence::default(),
                last_update_ms: now_ms,
            },
        );
    }

    /// Remove a session's entry, returning it when one existed.
    pub fn remove(&mut self, session: SessionId) -> Option<PresenceEntry> {
        self.entries.remove(&session)
    }

    /// Apply an inbound presence sample. Returns `false` when the sample is
    /// stale (its sequence number is not newer than the last accepted one)
    /// and must be discarded (Spec §7: discard stale sequence numbers per
    /// session).
    pub fn apply(
        &mut self,
        session: SessionId,
        presence: wire::Presence,
        last_accepted_sequence: u64,
        now_ms: u64,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(&session) else {
            return false;
        };
        if presence.sequence <= last_accepted_sequence {
            return false;
        }
        entry.presence = presence;
        entry.last_update_ms = now_ms;
        true
    }

    /// A session's current entry.
    #[must_use]
    pub fn get(&self, session: SessionId) -> Option<&PresenceEntry> {
        self.entries.get(&session)
    }

    /// The entry's display name, if registered.
    #[must_use]
    pub fn display_name(&self, session: SessionId) -> Option<&str> {
        self.entries.get(&session).map(|e| e.display_name.as_str())
    }

    /// Sessions whose last sample is older than `ttl_ms`, in ascending
    /// session order (deterministic: the room broadcasts departures in this
    /// order).
    pub fn expired(&self, now_ms: u64, ttl_ms: u64) -> Vec<SessionId> {
        let mut expired: Vec<SessionId> = self
            .entries
            .iter()
            .filter(|(_, entry)| now_ms.saturating_sub(entry.last_update_ms) > ttl_ms)
            .map(|(session, _)| *session)
            .collect();
        expired.sort();
        expired
    }

    /// Registered sessions.
    pub fn sessions(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.entries.keys().copied()
    }

    /// Number of live entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no session has live presence.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_model::SessionId;
    use uuid::Uuid;

    fn sid(n: u128) -> SessionId {
        SessionId::new(Uuid::from_u128(n))
    }

    fn presence(seq: u64) -> wire::Presence {
        wire::Presence {
            sequence: seq,
            ..wire::Presence::default()
        }
    }

    #[test]
    fn stale_sequences_are_discarded() {
        let mut registry = PresenceRegistry::default();
        registry.register(sid(1), "a", 0);
        assert!(registry.apply(sid(1), presence(5), 0, 10));
        // Equal or older sequence: stale.
        assert!(!registry.apply(sid(1), presence(5), 5, 20));
        assert!(!registry.apply(sid(1), presence(4), 5, 20));
        assert!(registry.apply(sid(1), presence(6), 5, 20));
        assert_eq!(registry.get(sid(1)).unwrap().presence.sequence, 6);
    }

    #[test]
    fn unregistered_sessions_cannot_apply() {
        let mut registry = PresenceRegistry::default();
        assert!(!registry.apply(sid(9), presence(1), 0, 0));
    }

    #[test]
    fn ttl_sweep_reports_only_expired_entries() {
        let mut registry = PresenceRegistry::default();
        registry.register(sid(1), "a", 1_000);
        registry.register(sid(2), "b", 50_000);
        // 44 s old at a 45 s TTL: not yet expired.
        assert!(registry.expired(45_000, 45_000).is_empty());
        // 45 s + 1 ms old: expired.
        assert_eq!(registry.expired(46_002, 45_000), vec![sid(1)]);
        assert_eq!(registry.expired(95_002, 45_000), vec![sid(1), sid(2)]);
        // The sweep consumed nothing (expiry is the caller's remove).
        assert_eq!(registry.len(), 2);
    }
}
