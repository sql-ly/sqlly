//! Agent calls in the desktop audit trail, next to what people do.

use sqlly_core::DatabaseType;

use crate::audit_trail::{AuditAction, AuditEntry};
use crate::mcp::audit::{AuditOutcome, AuditRecord};

/// The record's own SQL text is not taken over: the trail has rules of its own
/// for what may stay of a statement.
fn entry(record: &AuditRecord, sql: Option<(&str, DatabaseType)>) -> AuditEntry {
    let (action, reason) = match &record.outcome {
        AuditOutcome::Ok => (AuditAction::AgentCall, record.note.clone()),
        AuditOutcome::Refused(why) => (AuditAction::Refusal, Some(why.clone())),
        AuditOutcome::Error(why) => (AuditAction::AgentCall, Some(why.clone())),
    };
    let entry = AuditEntry {
        at: record.ts,
        actor: record
            .agent
            .as_ref()
            .map(|agent| agent.name.clone())
            .unwrap_or_default(),
        connection_id: record.connection_id,
        connection_name: record.connection_name.clone(),
        database: record.database.clone(),
        rows: record.rows.map(|rows| rows as u64),
        subject: Some(record.tool.clone()),
        reason,
        ..AuditEntry::new(action)
    };
    match sql {
        Some((sql, engine)) => entry.sql(sql, engine),
        None => entry,
    }
}

pub(crate) fn record(
    record: &AuditRecord,
    sql: Option<(&str, DatabaseType)>,
) -> Result<(), String> {
    crate::audit_trail::record(entry(record, sql)).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_statement_is_kept_without_its_keys_and_values() {
        for (engine, sql, kept) in [
            (DatabaseType::Redis, "SET session:ann secret", Some("SET")),
            (DatabaseType::Postgres, "SELECT $$secret$$", None),
            (DatabaseType::SqlServer, "SELECT 'secret' AS a", None),
        ] {
            let record = AuditRecord {
                ts: chrono::Utc::now(),
                tool: "propose_write".into(),
                connection_id: None,
                connection_name: Some("cache".into()),
                database: None,
                sql_hash: None,
                // What the record holds does not matter.
                sql_redacted: Some(sql.into()),
                duration_ms: None,
                rows: None,
                outcome: AuditOutcome::Ok,
                proposal_id: None,
                approval: None,
                note: None,
                agent: None,
            };
            let with_sql = entry(&record, Some((sql, engine)));
            assert!(with_sql.sql_sha256.is_some());
            if let Some(kept) = kept {
                assert_eq!(with_sql.sql_redacted.as_deref(), Some(kept));
            }
            for entry in [with_sql, entry(&record, None)] {
                let line = serde_json::to_string(&entry).unwrap();
                assert!(!line.contains("secret"), "{line}");
                assert!(!line.contains("session:ann"), "{line}");
            }
        }
    }
}
