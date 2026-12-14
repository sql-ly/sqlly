//! Snapshot, backup and receipt retention policies (Spec §12).

/// When the store compacts the event log into the snapshot row.
///
/// Spec §12: "Snapshot every 100 events or 4 MiB of events initially,
/// whichever first." The defaults here are exactly that; hosts may inject
/// tighter thresholds for tests or for very large documents, but never
/// looser without also widening the replay-on-open cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotPolicy {
    /// Event count since the last snapshot that forces compaction.
    pub max_events: u64,
    /// Sum of encoded event row bytes since the last snapshot that forces
    /// compaction.
    pub max_event_bytes: u64,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        Self {
            max_events: 100,
            // 4 MiB of event bytes.
            max_event_bytes: 4 * 1024 * 1024,
        }
    }
}

impl SnapshotPolicy {
    /// `true` when a store with this backlog must compact now.
    #[must_use]
    pub fn should_snapshot(
        &self,
        events_since_snapshot: u64,
        event_bytes_since_snapshot: u64,
    ) -> bool {
        events_since_snapshot >= self.max_events
            || event_bytes_since_snapshot >= self.max_event_bytes
    }
}

/// How many rolling file backups to keep.
///
/// Spec §12: "Retain rolling backups (initial 5)." Backups are cut before
/// open-repair and before snapshot compaction; the oldest is dropped when
/// the ring is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackupPolicy {
    /// Number of backups retained per store.
    pub keep: u32,
}

impl Default for BackupPolicy {
    fn default() -> Self {
        Self { keep: 5 }
    }
}

#[cfg(test)]
mod tests {
    use super::{BackupPolicy, SnapshotPolicy};

    #[test]
    fn default_policy_matches_spec_section_12() {
        let policy = SnapshotPolicy::default();
        assert_eq!(policy.max_events, 100);
        assert_eq!(policy.max_event_bytes, 4 * 1024 * 1024);
        assert_eq!(BackupPolicy::default().keep, 5);
    }

    #[test]
    fn threshold_trips_on_either_bound() {
        let policy = SnapshotPolicy::default();
        assert!(!policy.should_snapshot(99, 0));
        assert!(!policy.should_snapshot(0, (4 * 1024 * 1024) - 1));
        assert!(policy.should_snapshot(100, 0));
        assert!(policy.should_snapshot(0, 4 * 1024 * 1024));
    }
}
