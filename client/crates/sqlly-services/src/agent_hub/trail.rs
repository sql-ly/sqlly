//! Agent calls in the desktop audit trail, next to what people do.

use sha2::{Digest, Sha256};

use super::key::hex;
use crate::audit_trail::{AuditAction, AuditEntry};
use crate::mcp::audit::{AuditOutcome, AuditRecord};

fn entry(record: &AuditRecord, sql: Option<&str>) -> AuditEntry {
    let (action, reason) = match &record.outcome {
        AuditOutcome::Ok => (AuditAction::AgentCall, record.note.clone()),
        AuditOutcome::Refused(why) => (AuditAction::Refusal, Some(why.clone())),
        AuditOutcome::Error(why) => (AuditAction::AgentCall, Some(why.clone())),
    };
    AuditEntry {
        at: record.ts,
        action,
        actor: record
            .agent
            .as_ref()
            .map(|agent| agent.name.clone())
            .unwrap_or_default(),
        connection_id: record.connection_id,
        connection_name: record.connection_name.clone(),
        database: record.database.clone(),
        sql_sha256: sql.map(|sql| hex(Sha256::digest(sql.as_bytes()).as_slice())),
        sql_redacted: record.sql_redacted.clone(),
        rows: record.rows.map(|rows| rows as u64),
        subject: Some(record.tool.clone()),
        reason,
    }
}

pub(crate) fn record(record: &AuditRecord, sql: Option<&str>) -> Result<(), String> {
    crate::audit_trail::record(entry(record, sql)).map_err(|error| error.to_string())
}
