//! Bounded history: the replay log and the idempotency (dedupe) index.
//!
//! Both are hard-bounded (Spec §5.3: no unbounded queues). The replay log
//! evicts oldest-first; a client that falls behind the eviction front is
//! told to resync from a snapshot. The dedupe index evicts oldest-first too,
//! so a retried batch either finds its cached result or is genuinely new.

use sqlly_diagram_model::{ActorId, CommandId};
use sqlly_diagram_protocol::wire;
use std::collections::{HashMap, VecDeque};

/// Bounded ring of committed events, oldest first.
#[derive(Debug)]
pub struct ReplayLog {
    events: VecDeque<wire::CommittedBatch>,
    capacity: usize,
}

impl ReplayLog {
    /// A log holding at most `capacity` events.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            events: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// Append an event, evicting the oldest when full.
    pub fn push(&mut self, event: wire::CommittedBatch) {
        if self.events.len() == self.capacity {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    /// The revision of the oldest retained event (one past the eviction
    /// front). A client asking for events after `last_revision` can be
    /// served from the log only when `self.oldest_revision() <=
    /// last_revision + 1`.
    #[must_use]
    pub fn oldest_revision(&self) -> u64 {
        self.events.front().map_or(0, |event| event.revision)
    }

    /// True when every event after `last_revision` is still retained
    /// (`current_revision` is the room head).
    #[must_use]
    pub fn covers(&self, last_revision: u64, current_revision: u64) -> bool {
        if last_revision >= current_revision {
            return true;
        }
        match self.events.front() {
            Some(oldest) => oldest.revision <= last_revision + 1,
            None => false,
        }
    }

    /// Retained events with `revision > after_revision`, oldest first.
    #[must_use]
    pub fn events_after(&self, after_revision: u64) -> Vec<wire::CommittedBatch> {
        let start = self
            .events
            .partition_point(|event| event.revision <= after_revision);
        self.events.range(start..).cloned().collect()
    }

    /// Number of retained events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// True when nothing is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Idempotency key: `(actor, command_id)` per Spec §5.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct DedupeKey {
    /// Verified actor.
    pub actor: ActorId,
    /// The command's idempotency key.
    pub command_id: CommandId,
}

/// Bounded cache of processed command results, keyed by [`DedupeKey`]. A
/// retried batch that hits the cache re-receives its original result instead
/// of being applied twice.
///
/// Backed by a `HashMap` + `VecDeque` ring so insertion, lookup, and FIFO
/// eviction are all strictly O(1).
#[derive(Debug)]
pub struct DedupeIndex {
    map: HashMap<DedupeKey, wire::CommandResult>,
    order: VecDeque<DedupeKey>,
    capacity: usize,
}

impl DedupeIndex {
    /// A cache holding at most `capacity` results.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// Record a processed result, evicting the oldest entry in O(1) when full.
    pub fn insert(&mut self, key: DedupeKey, result: wire::CommandResult) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = result;
            return;
        }
        if self.map.len() == self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.map.insert(key, result);
        self.order.push_back(key);
    }

    /// The cached result for a key, if any.
    #[must_use]
    pub fn get(&self, key: &DedupeKey) -> Option<&wire::CommandResult> {
        self.map.get(key)
    }

    /// Number of cached results.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// True when the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_protocol::wire::CommandResult;
    use uuid::Uuid;

    fn batch(revision: u64) -> wire::CommittedBatch {
        wire::CommittedBatch {
            revision,
            command_id: vec![0u8; 16],
            actor_id: vec![0u8; 16],
            operations: vec![],
            state_hash: vec![],
        }
    }

    fn key(n: u128) -> DedupeKey {
        DedupeKey {
            actor: ActorId::new(Uuid::from_u128(n)),
            command_id: CommandId::new(Uuid::from_u128(n + 1000)),
        }
    }

    #[test]
    fn replay_log_evicts_oldest_and_reports_coverage() {
        let mut log = ReplayLog::new(3);
        log.push(batch(1));
        log.push(batch(2));
        log.push(batch(3));
        log.push(batch(4));
        assert_eq!(log.oldest_revision(), 2);
        assert_eq!(log.len(), 3);
        // A client at revision 1 can still be served (gap of one event).
        assert!(log.covers(1, 4));
        // A client at revision 0 cannot: event 1 was evicted.
        assert!(!log.covers(0, 4));
        assert!(log.covers(4, 4));
        assert_eq!(log.events_after(2).len(), 2);
    }

    #[test]
    fn dedupe_index_is_bounded_and_insertion_ordered() {
        let mut index = DedupeIndex::new(2);
        index.insert(key(1), CommandResult::default());
        index.insert(key(2), CommandResult::default());
        index.insert(key(3), CommandResult::default());
        assert_eq!(index.len(), 2);
        assert!(index.get(&key(1)).is_none(), "oldest entry evicted");
        assert!(index.get(&key(3)).is_some());
    }
}
