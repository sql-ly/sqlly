//! What each key did, read from the MCP activity log.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::mcp::audit::{AuditOutcome, AuditRecord};

/// Records looked through. The log itself keeps more.
pub const LOOK_BACK: usize = 5_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub calls: usize,
    pub refused: usize,
    pub failed: usize,
    pub rows: u64,
    pub last_used: Option<DateTime<Utc>>,
}

pub fn of_key(records: &[AuditRecord], key: Uuid) -> Vec<&AuditRecord> {
    records
        .iter()
        .filter(|record| record.agent.as_ref().is_some_and(|agent| agent.key == key))
        .collect()
}

pub fn summarize(records: &[AuditRecord], key: Uuid) -> Summary {
    let mut out = Summary::default();
    for record in of_key(records, key) {
        // A probe belongs to the call that made it.
        if record.tool != "generated_query" {
            out.calls += 1;
        }
        match record.outcome {
            AuditOutcome::Ok => {}
            AuditOutcome::Refused(_) => out.refused += 1,
            AuditOutcome::Error(_) => out.failed += 1,
        }
        out.rows += record.rows.unwrap_or(0) as u64;
        out.last_used = out.last_used.max(Some(record.ts));
    }
    out
}
