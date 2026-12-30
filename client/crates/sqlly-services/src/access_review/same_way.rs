//! Stops reading a connection whose saved tunnel is changed during a collection. The queries look
//! the tunnel up each time, so the next one could reach another server.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use sqlly_core::{ConnectionId, ConnectionProfile, StudioResult};
use tokio::sync::mpsc;

use super::collect::CollectTarget;
use crate::query::{QueryEvent, QueryExecutor, QueryHandle};

pub(super) const TUNNEL_CHANGED: &str = "the saved tunnel of this connection was changed during the collection, so this may be another server; collect again";

/// Tells one way to a connection's server from another, or `None` for a direct connection.
pub(super) type WayTo = dyn Fn(&ConnectionProfile) -> Option<String> + Send + Sync;

pub(super) struct SameWay<'a> {
    inner: &'a dyn QueryExecutor,
    way: &'a WayTo,
    at_start: HashMap<ConnectionId, Option<String>>,
    /// Once changed, a connection stays unread, even when somebody changes the tunnel back.
    changed: Mutex<HashSet<ConnectionId>>,
}

impl<'a> SameWay<'a> {
    pub fn new(inner: &'a dyn QueryExecutor, way: &'a WayTo, targets: &[CollectTarget]) -> Self {
        let at_start = targets
            .iter()
            .map(|t| (t.profile.id, way(&t.profile)))
            .collect();
        Self {
            inner,
            way,
            at_start,
            changed: Mutex::default(),
        }
    }

    pub fn changed(&self, profile: &ConnectionProfile) -> bool {
        let mut changed = self.changed.lock().unwrap_or_else(PoisonError::into_inner);
        if self.at_start.get(&profile.id) != Some(&(self.way)(profile)) {
            changed.insert(profile.id);
        }
        changed.contains(&profile.id)
    }
}

#[async_trait]
impl QueryExecutor for SameWay<'_> {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_full_values(profile, None, sql, row_buffer)
            .await
    }

    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        if !self.changed(profile) {
            return self
                .inner
                .execute_full_values(profile, session, sql, row_buffer)
                .await;
        }
        let (tx, events) = mpsc::channel(1);
        let message = TUNNEL_CHANGED.to_string();
        // An empty channel of one never refuses its first event.
        let _ = tx.try_send(QueryEvent::Error { message });
        Ok(QueryHandle {
            task_id: String::new(),
            events,
        })
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        self.inner.cancel(task_id).await
    }
}
