//! Trial runs of a change (`simulate_write`), rolled back afterwards.
//!
//! Exactly one plain `INSERT`, `UPDATE`, `DELETE` or `MERGE` runs in a
//! transaction that ends with `ROLLBACK`, with a time limit. The answer holds
//! the number of rows, rows from `RETURNING`, and errors of constraints and
//! triggers. The statement really runs, so everything that is not known to be
//! undone by a rollback is refused before it is sent.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlly_core::CellValue;
use sqlly_core::ConnectionKind;
use sqlly_core::connection::ConnectionProfile;
use sqlly_intel::query::safety::{apply_connection_policy_for, plain_write_violation};
use sqlly_lang::sqlmodel::DatabaseType;

use crate::query::{EPHEMERAL_LANE_PREFIX, QueryEvent};
use crate::services::Services;

const SIMULATION_TIMEOUT: Duration = Duration::from_secs(10);

const ROLLED_BACK: &str = "This trial run was rolled back. Triggers, sequences and automatic numbering may still have had an effect.";
const UNCONFIRMED: &str = "SQLly could not confirm that this trial run was rolled back. Check the data before you send the change.";
const NOT_RUN: &str = "Nothing was run. Use propose_write, so that the user can review the change.";

/// The column in which a batch on SQL Server reports, as its last row, how many
/// transactions are open.
const OPEN_TRANSACTIONS: &str = "sqlly_open_transactions";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteSimulationResult {
    /// Without it nothing was sent, and `error` says why.
    pub supported: bool,
    /// The server confirmed the rollback.
    pub rolled_back: bool,
    pub affected_rows: Option<u64>,
    pub error: Option<String>,
    pub sample_columns: Vec<String>,
    pub sample_rows: Vec<Vec<String>>,
    pub notes: Vec<String>,
    pub duration_ms: u64,
}

/// Whether a trial run is possible on `db_type`: only on databases whose
/// rollback SQLly relies on and tests, and on services that host them.
pub fn supports_dry_run(db_type: DatabaseType) -> bool {
    matches!(
        db_type,
        DatabaseType::Postgres
            | DatabaseType::AmazonAuroraPostgres
            | DatabaseType::AmazonRdsPostgres
            | DatabaseType::AzurePostgresFlexible
            | DatabaseType::CloudSqlPostgres
            | DatabaseType::Neon
            | DatabaseType::Supabase
            | DatabaseType::SqlServer
            | DatabaseType::AzureSqlDatabase
            | DatabaseType::Sqlite
    )
}

/// `sql` in a transaction that ends with `ROLLBACK`, or why it gets no trial
/// run.
pub fn build_dry_run_batch(sql: &str, db_type: DatabaseType) -> Result<String, String> {
    if !supports_dry_run(db_type) {
        return Err(format!(
            "SQLly has no trial run for {}, because it can't be sure there that a rollback undoes everything. {NOT_RUN}",
            db_type.display_name()
        ));
    }
    if let Some(why) = plain_write_violation(db_type, sql) {
        return Err(format!(
            "A trial run takes exactly one plain INSERT, UPDATE, DELETE or MERGE, and this is not one: {why}. {NOT_RUN}"
        ));
    }
    let stmt = sql.trim().trim_end_matches(';').trim_end();
    // On lines of their own, so that a comment at the end stays one.
    Ok(if db_type.connection_kind() == ConnectionKind::Tds {
        format!(
            "SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n{stmt}\n;\nSELECT @@ROWCOUNT AS affected_rows;\nROLLBACK TRANSACTION;\nSELECT @@TRANCOUNT AS {OPEN_TRANSACTIONS};"
        )
    } else {
        format!("BEGIN;\n{stmt}\n;\nROLLBACK;")
    })
}

/// Asks what kind of server answers, which can be another one than the
/// connection says. SQLite is a file and needs no question.
fn kind_query(db_type: DatabaseType) -> Option<&'static str> {
    match db_type.connection_kind() {
        ConnectionKind::Tds => {
            Some("SELECT CONVERT(varchar(10), SERVERPROPERTY('EngineEdition')) AS server_kind")
        }
        ConnectionKind::PostgresWire => Some("SELECT version() AS server_kind"),
        _ => None,
    }
}

/// Whether the answer to [`kind_query`] is the database itself.
fn is_itself(db_type: DatabaseType, answer: &str) -> bool {
    if db_type.connection_kind() == ConnectionKind::Tds {
        // SQL Server, Azure SQL Database, Managed Instance, Edge, and the SQL
        // database in Fabric. Not the warehouses of Synapse and Fabric.
        return matches!(
            answer.trim(),
            "1" | "2" | "3" | "4" | "5" | "8" | "9" | "12"
        );
    }
    let Some(rest) = answer.trim().strip_prefix("PostgreSQL ") else {
        return false;
    };
    let version = rest.split_whitespace().next().unwrap_or_default();
    let digits = version.find(|c: char| !c.is_ascii_digit());
    let (major, minor) = version.split_at(digits.unwrap_or(version.len()));
    let released = minor.chars().all(|c| c.is_ascii_digit() || c == '.')
        || ["beta", "rc", "devel"]
            .iter()
            .any(|own| minor.starts_with(own));
    let lower = rest.to_ascii_lowercase();
    major.parse::<u32>().is_ok_and(|major| major >= 9)
        && released
        && !minor.contains('-')
        && ![
            "cloudberry",
            "cockroach",
            "crate",
            "gaussdb",
            "greenplum",
            "materialize",
            "redshift",
            "risingwave",
            "warehousepg",
            "yugabyte",
            "-yb-",
        ]
        .iter()
        .any(|other| lower.contains(other))
}

/// Refuses a server that is not the database the connection says, or that
/// does not tell.
async fn check_server(services: &Services, profile: &ConnectionProfile) -> Result<(), String> {
    let Some(query) = kind_query(profile.database_type) else {
        return Ok(());
    };
    let run = run_batch(services, profile, query, 1).await;
    if let Err(error) = run.end {
        return Err(format!(
            "SQLly could not find out what kind of server this is: {error}. {NOT_RUN}"
        ));
    }
    let answer = run.sample_rows.first().and_then(|row| row.first());
    if !answer.is_some_and(|answer| is_itself(profile.database_type, answer)) {
        return Err(format!(
            "This server is not known to be {}, so SQLly can't be sure that a rollback undoes everything there. {NOT_RUN}",
            profile.database_type.display_name()
        ));
    }
    Ok(())
}

/// What a batch returned, and whether it ran to its end.
struct BatchRun {
    sample_columns: Vec<String>,
    sample_rows: Vec<Vec<String>>,
    returned_rows: u64,
    affected_rows: Option<u64>,
    /// What the last result said, if it was the report on open transactions.
    open_transactions: Option<u64>,
    end: Result<(), String>,
}

/// One result of a batch.
#[derive(Default)]
struct Answer {
    columns: Vec<String>,
    first_rows: Vec<Vec<CellValue>>,
    returned_rows: u64,
}

impl Answer {
    fn number(&self) -> Option<u64> {
        self.first_rows.first()?.first().and_then(cell_to_u64)
    }
}

async fn run_batch(
    services: &Services,
    profile: &ConnectionProfile,
    batch: &str,
    max_sample_rows: usize,
) -> BatchRun {
    let mut run = BatchRun {
        sample_columns: Vec::new(),
        sample_rows: Vec::new(),
        returned_rows: 0,
        affected_rows: None,
        open_transactions: None,
        end: Err("the connection ended before the server had finished".into()),
    };
    // A session of its own for each trial run.
    let lane = format!("{EPHEMERAL_LANE_PREFIX}trial-run-{}", uuid::Uuid::new_v4());
    let timed_out = || Err("the server did not finish within 10 seconds".to_string());
    let started = tokio::time::timeout(
        SIMULATION_TIMEOUT,
        services
            .queries
            .execute_in_session(profile, Some(&lane), batch, 256),
    )
    .await;
    let handle = match started {
        Ok(Ok(handle)) => handle,
        Ok(Err(error)) => {
            run.end = Err(error.to_string());
            return run;
        }
        Err(_) => {
            run.end = timed_out();
            return run;
        }
    };
    let task_id = handle.task_id.clone();
    let mut events = handle.events;
    // By number: results are announced on another channel than their rows, so
    // the last one announced need not be the one that rows belong to.
    let mut answers: BTreeMap<usize, Answer> = BTreeMap::new();
    let mut row_counts: Vec<u64> = Vec::new();

    let drain = tokio::time::timeout(SIMULATION_TIMEOUT, async {
        while let Some(event) = events.recv().await {
            match event {
                QueryEvent::ResultSet { index, columns } => {
                    answers.entry(index).or_default().columns =
                        columns.into_iter().map(|c| c.name).collect();
                }
                QueryEvent::Rows { index, rows } => {
                    let answer = answers.entry(index).or_default();
                    answer.returned_rows += rows.len() as u64;
                    let room = max_sample_rows.max(1) - answer.first_rows.len();
                    answer.first_rows.extend(rows.into_iter().take(room));
                }
                QueryEvent::RowCount { rows_affected, .. } => {
                    row_counts.push(rows_affected);
                }
                QueryEvent::Error { message } => {
                    run.end = Err(message);
                    break;
                }
                // Only now has the last statement, the ROLLBACK, run too.
                QueryEvent::Completed { .. } => {
                    run.end = Ok(());
                    break;
                }
                QueryEvent::Cancelled => {
                    run.end = Err("it was stopped before the server had finished".into());
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    if drain.is_err() {
        let _ = services.queries.cancel(&task_id).await;
        run.end = timed_out();
    }
    // On SQL Server the batch ends with two results of its own. Told by their
    // place, because the change may return a column of the same name.
    let mut answers: Vec<Answer> = answers.into_values().collect();
    let mut explicit_affected = None;
    if answers
        .last()
        .is_some_and(|a| a.columns == [OPEN_TRANSACTIONS])
    {
        run.open_transactions = answers.pop().and_then(|a| a.number());
        if answers
            .last()
            .is_some_and(|a| a.columns == ["affected_rows"])
        {
            explicit_affected = answers.pop().and_then(|a| a.number());
        }
    }
    if let Some(sample) = answers.into_iter().find(|a| a.returned_rows > 0) {
        run.returned_rows = sample.returned_rows;
        run.sample_columns = sample.columns;
        run.sample_rows = sample
            .first_rows
            .iter()
            .take(max_sample_rows)
            .map(|row| row.iter().map(cell_to_string).collect())
            .collect();
    }
    if run.end.is_ok() {
        // The app forwards only a part of a large result, so the driver's count
        // can be higher than the rows that came. `BEGIN` and `ROLLBACK` report 0.
        let returned = (run.returned_rows > 0).then_some(run.returned_rows);
        run.affected_rows = explicit_affected.or(row_counts.iter().copied().max().max(returned));
    }
    run
}

/// Runs `sql` against `profile` in a transaction that is rolled back.
///
/// Callers must never invoke this on a production connection.
pub async fn simulate_write(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    max_sample_rows: usize,
) -> WriteSimulationResult {
    let started = Instant::now();
    let mut sim_profile = profile.clone();
    sim_profile.enforce_read_only = false;
    sim_profile.block_all_but_select = false;
    // The batch has its own rollback.
    sim_profile.auto_wrap_rollback = false;

    let allowed = build_dry_run_batch(sql, profile.database_type).and_then(|batch| {
        match apply_connection_policy_for(&sim_profile, &batch) {
            Ok(_) => Ok(batch),
            Err(error) => Err(format!(
                "This connection does not allow a trial run: {error}. {NOT_RUN}"
            )),
        }
    });
    let checked = match allowed {
        Ok(batch) => check_server(services, &sim_profile).await.map(|()| batch),
        Err(why) => Err(why),
    };
    let batch = match checked {
        Ok(batch) => batch,
        Err(why) => {
            return WriteSimulationResult {
                supported: false,
                rolled_back: false,
                affected_rows: None,
                error: Some(why),
                sample_columns: Vec::new(),
                sample_rows: Vec::new(),
                notes: Vec::new(),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
    };

    let mut run = run_batch(services, &sim_profile, &batch, max_sample_rows).await;
    if profile.database_type.connection_kind() == ConnectionKind::Tds
        && run.end.is_ok()
        && run.open_transactions != Some(0)
    {
        run.end = Err("the server did not report the end of the transaction".into());
    }
    let rolled_back = run.end.is_ok();
    let note = if rolled_back {
        ROLLED_BACK
    } else {
        UNCONFIRMED
    };
    let mut notes = vec![note.to_string()];
    let returned_rows = run.returned_rows.max(run.affected_rows.unwrap_or(0));
    if rolled_back && run.returned_rows > 0 && returned_rows > run.sample_rows.len() as u64 {
        notes.push(format!(
            "Sample output truncated to {} of {} returned rows.",
            run.sample_rows.len(),
            returned_rows
        ));
    }
    WriteSimulationResult {
        supported: true,
        rolled_back,
        affected_rows: run.affected_rows,
        error: run.end.err(),
        sample_columns: run.sample_columns,
        sample_rows: run.sample_rows,
        notes,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// Render a [`WriteSimulationResult`] as concise GitHub-flavored Markdown.
pub fn format_simulation_markdown(res: &WriteSimulationResult) -> String {
    let mut out = String::from("# Write Simulation (Dry-Run)\n\n");
    out.push_str(&format!(
        "- **Supported:** {}\n- **Rolled back:** {}\n- **Duration:** {} ms\n",
        if res.supported { "yes" } else { "no" },
        if res.rolled_back {
            "yes"
        } else {
            "not confirmed"
        },
        res.duration_ms
    ));
    if let Some(n) = res.affected_rows {
        out.push_str(&format!("- **Affected rows:** {n}\n"));
    }
    if let Some(err) = &res.error {
        out.push_str(&format!("\n## Error\n\n```\n{err}\n```\n"));
    }
    if !res.sample_columns.is_empty() && !res.sample_rows.is_empty() {
        out.push_str(&format!(
            "\n## Sample Returned Rows ({})\n\n|",
            res.sample_rows.len()
        ));
        for col in &res.sample_columns {
            out.push_str(&format!(" {} |", escape_md(col)));
        }
        out.push_str("\n|");
        for _ in &res.sample_columns {
            out.push_str(" --- |");
        }
        out.push('\n');
        for row in &res.sample_rows {
            out.push('|');
            for cell in row {
                out.push_str(&format!(" {} |", escape_md(cell)));
            }
            out.push('\n');
        }
    }
    if !res.notes.is_empty() {
        out.push_str("\n## Notes\n\n");
        for note in &res.notes {
            out.push_str(&format!("- {note}\n"));
        }
    }
    out
}

fn escape_md(s: &str) -> String {
    s.replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
        .replace('|', "\\|")
}

fn cell_to_string(cell: &CellValue) -> String {
    match cell {
        CellValue::Null => "NULL".into(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(n) => n.to_string(),
        CellValue::String(s) => s.clone(),
        CellValue::Bytes(b) => format!("<bytes {}>", b.len()),
    }
}

fn cell_to_u64(cell: &CellValue) -> Option<u64> {
    match cell {
        CellValue::I64(n) if *n >= 0 => Some(*n as u64),
        CellValue::F64(n) if *n >= 0.0 => Some(*n as u64),
        CellValue::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// What a pretend server answers to [`kind_query`], if `sql` asks that.
#[cfg(test)]
pub(crate) fn kind_answer(sql: &str) -> Option<&'static str> {
    if sql.ends_with("'EngineEdition')) AS server_kind") {
        return Some("3");
    }
    (sql == "SELECT version() AS server_kind").then_some("PostgreSQL 16.4 on x86_64, 64-bit")
}

#[cfg(test)]
#[path = "simulate_tests.rs"]
mod tests;
