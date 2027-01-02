//! What the connection's rules allow here, and what leaves a trace: requests
//! by the Production rules, and every change on the audit trail and in the
//! query history.

use std::time::Instant;

use sqlly_core::ConnectionProfile;
use sqlly_intel::query::safety::ProductionDecision;
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry, rules::Rules};
use sqlly_services::query::docstore::allows_writes;
use sqlly_services::tool_read::ReadError;

use crate::app::production_rules::is_production;
use crate::connection::ConnectionStore;
use crate::mutation_review::SafetyFeatures;
use crate::query_history::{HistoryOutcome, HistoryProvenance, HistoryRecord, QueryHistory};

/// Whether one document may be changed from the page. It has no rollback, no
/// AI review and does not see an unlocked production, so where one of them is
/// asked for the change belongs in a query tab.
pub fn may_change(profile: &ConnectionProfile, store: &ConnectionStore) -> bool {
    let safety = SafetyFeatures::effective_for_profile(profile, store);
    allows_writes(profile)
        && !safety.selects_only()
        && !safety.use_outer_transaction_rollback_scope
        && !safety.require_ai_review_for_data_changes
        && safety.production_guard().decide(None, Instant::now()) != ProductionDecision::ReadOnly
}

/// The Production row limit of `profile`, if it has one.
pub fn row_limit(profile: &ConnectionProfile) -> Option<usize> {
    Rules::load()
        .row_limit_for(is_production(profile))
        .map(|limit| usize::try_from(limit).unwrap_or(usize::MAX))
}

/// `cap`, or the row limit when that is lower.
pub fn within(limit: Option<usize>, cap: usize) -> usize {
    limit.map_or(cap, |limit| limit.min(cap))
}

/// One request of the page, and where it goes.
#[derive(Clone)]
pub struct Request {
    pub profile: ConnectionProfile,
    pub database: Option<String>,
    pub statement: String,
    /// Changes are always on record; reads where the rules want them.
    pub change: bool,
}

impl Request {
    fn wanted(&self) -> bool {
        self.change || Rules::load().records_statements(is_production(&self.profile))
    }

    fn entry(&self, how: &str, rows: Option<u64>) -> AuditEntry {
        let mut entry = AuditEntry::new(AuditAction::Query)
            .on(&self.profile)
            .sql(&self.statement, self.profile.database_type)
            .subject(format!("{how}, on the Documents page"));
        if self.database.is_some() {
            entry.database = self.database.clone();
        }
        entry.rows = rows;
        entry
    }

    async fn note(&self, how: &'static str, rows: Option<u64>) -> Result<(), String> {
        let request = self.clone();
        tokio::task::spawn_blocking(move || {
            if !request.wanted() {
                return Ok(());
            }
            audit_trail::record(request.entry(how, rows)).map_err(|error| error.to_string())
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
    }

    /// Put the request on record before it is sent. One that cannot be
    /// recorded is not sent.
    pub async fn admit(&self) -> Result<(), String> {
        self.note("started", None).await
    }

    /// Put on record how the request ended.
    pub async fn ended(&self, end: &End) -> Result<(), String> {
        self.note(end.word(), end.rows).await
    }

    /// Add a change to the query history, without its passwords.
    pub async fn remember(&self, end: End, took: std::time::Duration) {
        let request = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let shown = sqlly_core::mask_statement_secrets(
                &request.statement,
                request.profile.database_type,
            );
            QueryHistory::new().log(&HistoryRecord {
                sql: &shown,
                engine: Some(request.profile.database_type),
                server: &request.profile.server,
                database: request.database.as_deref(),
                duration_ms: u64::try_from(took.as_millis()).ok(),
                outcome: end.outcome,
                provenance: HistoryProvenance::Manual,
                affected_rows: end.rows,
                rollback_sql: None,
            });
        })
        .await;
    }
}

/// How a request ended, with the documents it read or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    pub outcome: HistoryOutcome,
    pub rows: Option<u64>,
}

impl End {
    pub fn of(result: Result<Option<u64>, &ReadError>) -> Self {
        let (outcome, rows) = match result {
            Ok(rows) => (HistoryOutcome::Succeeded, rows),
            Err(ReadError::Cancelled) => (HistoryOutcome::Cancelled, None),
            Err(_) => (HistoryOutcome::Failed, None),
        };
        Self { outcome, rows }
    }

    fn word(&self) -> &'static str {
        match self.outcome {
            HistoryOutcome::Succeeded => "finished",
            HistoryOutcome::Cancelled => "cancelled",
            HistoryOutcome::Failed => "failed",
            HistoryOutcome::Unknown => "ended without an answer",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretRef};

    fn profile() -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("shop", "localhost", "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::MongoDb;
        profile.block_all_but_select = false;
        profile.auto_wrap_rollback = false;
        profile
    }

    #[test]
    fn production_and_read_only_connections_are_not_changed_here() {
        let dir = tempfile::tempdir().unwrap();
        let store = &ConnectionStore::from_path(dir.path().join("connections.json"));
        let open = profile();
        assert!(may_change(&open, store));
        let mut production = open.clone();
        production.production_override = Some(true);
        assert!(!may_change(&production, store));
        let mut read_only = open.clone();
        read_only.block_all_but_select = true;
        assert!(!may_change(&read_only, store));
        let mut rollback = open;
        rollback.auto_wrap_rollback = true;
        assert!(!may_change(&rollback, store));
    }

    #[test]
    fn a_lower_row_limit_wins() {
        assert_eq!(within(None, 50), 50);
        assert_eq!(within(Some(10), 50), 10);
        assert_eq!(within(Some(100), 50), 50);
    }

    #[test]
    fn a_change_is_recorded_without_its_values() {
        let request = Request {
            profile: profile(),
            database: Some("shop".into()),
            statement: "db.users.insertOne({name: 'Ana Example'})".into(),
            change: true,
        };
        assert!(request.wanted());
        let entry = request.entry("started", None);
        assert_eq!(entry.database.as_deref(), Some("shop"));
        assert!(entry.sql_sha256.is_some());
        assert!(!format!("{entry:?}").contains("Ana Example"));
    }

    #[test]
    fn an_end_says_what_happened() {
        assert_eq!(End::of(Ok(Some(1))).word(), "finished");
        assert_eq!(End::of(Err(&ReadError::Cancelled)).word(), "cancelled");
        let failed = End::of(Err(&ReadError::Failed("x".into())));
        assert_eq!((failed.word(), failed.rows), ("failed", None));
    }
}
