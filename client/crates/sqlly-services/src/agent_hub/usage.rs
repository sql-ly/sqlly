//! How much each key used, shared by every process that serves it, so opening
//! a second session does not double a limit.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::key::AgentScope;
use super::store::lock;
use crate::mcp::heartbeat::write_private_atomic;
use crate::mcp::rate_limit::{RateClass, format_rate_limited};

const MINUTE_MS: i64 = 60_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// When each call of the last minute was made, in Unix milliseconds.
    #[serde(default)]
    queries: Vec<i64>,
    #[serde(default)]
    changes: Vec<i64>,
    #[serde(default)]
    day: Option<NaiveDate>,
    #[serde(default)]
    rows: u64,
}

impl Usage {
    /// Rows that count for `day`. When the stored day is the next one, the
    /// clock went back over midnight, which must not start the count again.
    pub fn rows_on(&self, day: NaiveDate) -> u64 {
        let counts = self.day.is_some() && (self.day == Some(day) || self.day == day.succ_opt());
        if counts { self.rows } else { 0 }
    }
}

fn path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join("usage").join(format!("{id}.json"))
}

/// What a key used so far. A file that cannot be read is an error, so a limit
/// is never forgotten.
pub fn read(dir: &Path, id: Uuid) -> Result<Usage, String> {
    match std::fs::read_to_string(path(dir, id)) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("the usage of this agent key could not be read: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Usage::default()),
        Err(error) => Err(format!(
            "the usage of this agent key could not be read: {error}"
        )),
    }
}

fn update<T>(
    dir: &Path,
    id: Uuid,
    change: impl FnOnce(&mut Usage) -> Result<T, String>,
) -> Result<T, String> {
    let _lock = lock(&dir.join("usage").join(format!("{id}.lock")))?;
    let mut usage = read(dir, id)?;
    let out = change(&mut usage)?;
    let bytes = serde_json::to_vec(&usage).map_err(|error| error.to_string())?;
    write_private_atomic(&path(dir, id), &bytes)?;
    Ok(out)
}

pub(super) fn forget(dir: &Path, id: Uuid) {
    let _ = std::fs::remove_file(path(dir, id));
    let _ = std::fs::remove_file(dir.join("usage").join(format!("{id}.lock")));
}

/// Count `n` calls against the key's limit per minute, or say how long to
/// wait. A call that weighs more than the whole limit still runs once the
/// minute is free, as in [`crate::mcp::rate_limit`].
pub fn take(
    dir: &Path,
    id: Uuid,
    scope: &AgentScope,
    class: RateClass,
    n: u32,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let now = now.timestamp_millis();
    update(dir, id, |usage| {
        let (calls, limit) = match class {
            RateClass::Query => (&mut usage.queries, scope.queries_per_minute),
            RateClass::Write | RateClass::Ddl => (&mut usage.changes, scope.changes_per_minute),
        };
        calls.retain(|at| (now - MINUTE_MS..=now).contains(at));
        if limit == 0 {
            return Err(format_rate_limited(Duration::from_secs(3600), class));
        }
        let (limit, n) = (limit as usize, (n.max(1) as usize).min(limit as usize));
        if calls.len() + n > limit {
            // The call that has to fall out of the minute first.
            let oldest = calls[calls.len() + n - limit - 1];
            let wait = (oldest + MINUTE_MS - now).max(1) as u64;
            return Err(format_rate_limited(Duration::from_millis(wait), class));
        }
        calls.extend(std::iter::repeat_n(now, n));
        Ok(())
    })
}

/// Refuse when the day's rows are used up.
pub fn check_rows(
    dir: &Path,
    id: Uuid,
    scope: &AgentScope,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let Some(limit) = scope.rows_per_day else {
        return Ok(());
    };
    let used = read(dir, id)?.rows_on(now.date_naive());
    if used < limit {
        Ok(())
    } else {
        Err(row_limit(limit))
    }
}

/// Count rows read from a database; an error once the day's limit is passed.
pub fn add_rows(
    dir: &Path,
    id: Uuid,
    scope: &AgentScope,
    rows: u64,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let used = update(dir, id, |usage| {
        let day = now.date_naive();
        usage.rows = usage.rows_on(day).saturating_add(rows);
        if usage.day.is_none() || usage.day != day.succ_opt() {
            usage.day = Some(day);
        }
        Ok(usage.rows)
    })?;
    match scope.rows_per_day {
        Some(limit) if used > limit => Err(row_limit(limit)),
        _ => Ok(()),
    }
}

fn row_limit(limit: u64) -> String {
    format!(
        "refused: this agent key has read its {limit} rows for today; the count starts again at midnight UTC"
    )
}
