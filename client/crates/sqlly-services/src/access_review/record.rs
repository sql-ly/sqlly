//! Records every statement a collection runs, so the evidence lists what was really sent to the
//! server rather than a hand-kept copy of it.

use std::sync::{LazyLock, Mutex};

use async_trait::async_trait;
use regex::Regex;
use sqlly_core::{ConnectionProfile, StudioResult};
use tokio::sync::mpsc;

use super::model::{QueryRun, RecordedQuery};
use crate::query::{QueryEvent, QueryExecutor, QueryHandle};
use crate::security_simulator::adapters::CONNECTION_ENDED;
use crate::security_simulator::{REDACTED_MARKER, redact_sensitive_text};

pub struct RecordingExecutor<'a> {
    inner: &'a dyn QueryExecutor,
    server: String,
    log: std::sync::Arc<Mutex<Vec<RecordedQuery>>>,
}

impl<'a> RecordingExecutor<'a> {
    pub fn new(inner: &'a dyn QueryExecutor, server: impl Into<String>) -> Self {
        Self {
            inner,
            server: server.into(),
            log: Default::default(),
        }
    }

    pub fn take(&self) -> Vec<RecordedQuery> {
        std::mem::take(&mut self.log.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Adds the run and returns where to write its outcome.
    fn begin(&self, profile: &ConnectionProfile, sql: &str) -> (usize, usize) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let query = match log.iter().position(|q| q.sql == sql) {
            Some(n) => n,
            None => {
                log.push(RecordedQuery {
                    sql: sql.to_string(),
                    runs: Vec::new(),
                });
                log.len() - 1
            }
        };
        log[query].runs.push(QueryRun {
            server: self.server.clone(),
            database: profile.database.clone().filter(|d| !d.trim().is_empty()),
            started_at_utc: chrono::Utc::now().to_rfc3339(),
            rows: 0,
            error: None,
        });
        (query, log[query].runs.len() - 1)
    }
}

/// Oracle's `user/password@host`, and a password quoted after `IDENTIFIED BY` or `PASSWORD`, which
/// a server repeats when the statement or connect string is at fault.
static QUOTED_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(identified\s+by\s+|password\s+|[\w$\#.]+/)("(?:[^"]|"")*"|'(?:[^']|'')*'|[^\s/@"']+@)"#,
    )
    .expect("quoted secret regex")
});

pub(super) fn scrub(text: &str) -> String {
    let text = QUOTED_SECRET.replace_all(text, |c: &regex::Captures<'_>| {
        let end = if c[2].ends_with('@') { "@" } else { "" };
        format!("{}{REDACTED_MARKER}{end}", &c[1])
    });
    redact_sensitive_text(&text, true, false).0
}

fn finish(
    log: &Mutex<Vec<RecordedQuery>>,
    (query, run): (usize, usize),
    rows: u64,
    error: Option<String>,
) {
    let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = log.get_mut(query).and_then(|q| q.runs.get_mut(run)) {
        entry.rows = rows;
        entry.error = error;
    }
}

#[async_trait]
impl QueryExecutor for RecordingExecutor<'_> {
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
        let slot = self.begin(profile, sql);
        let mut handle = match self
            .inner
            .execute_full_values(profile, session, sql, row_buffer)
            .await
        {
            Ok(handle) => handle,
            Err(e) => {
                finish(&self.log, slot, 0, Some(scrub(&e.to_string())));
                return Err(e);
            }
        };
        // The catalog reads are small and drained at once by the caller, so buffering the events
        // here costs little and needs no task spawning (which the browser build lacks).
        let mut events = Vec::new();
        let (mut rows, mut error, mut ended) = (0u64, None, false);
        while let Some(event) = handle.events.recv().await {
            let last = match &event {
                QueryEvent::Rows { rows: batch, .. } => {
                    rows += batch.len() as u64;
                    false
                }
                QueryEvent::Error { message } => {
                    error = Some(scrub(message));
                    true
                }
                QueryEvent::Cancelled => {
                    error = Some("cancelled".to_string());
                    true
                }
                QueryEvent::Completed { .. } => true,
                _ => false,
            };
            events.push(event);
            if last {
                ended = true;
                break;
            }
        }
        if !ended {
            // A stream that just stops may be missing rows; without this it reads as a full result.
            let message = CONNECTION_ENDED.to_string();
            error = Some(message.clone());
            events.push(QueryEvent::Error { message });
        }
        finish(&self.log, slot, rows, error);
        let (tx, rx) = mpsc::channel(events.len().max(1));
        for event in events {
            // Capacity equals the event count, so this never waits.
            let _ = tx.try_send(event);
        }
        Ok(QueryHandle {
            task_id: handle.task_id,
            events: rx,
        })
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        self.inner.cancel(task_id).await
    }
}
