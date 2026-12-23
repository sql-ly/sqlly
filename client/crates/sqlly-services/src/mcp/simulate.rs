//! Dry-run write verification (`simulate_write`) via a rolled-back transaction.
//!
//! Wraps a single DML statement (`INSERT`, `UPDATE`, `DELETE`, `MERGE`) in an
//! explicit transaction that ALWAYS ends with `ROLLBACK`, executes it with a
//! bounded timeout, and returns affected row counts, optional `RETURNING`
//! sample rows, and any constraint/trigger errors without persisting changes.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sqlly_core::CellValue;
use sqlly_core::connection::ConnectionProfile;
use sqlly_intel::query::safety::is_single_statement_for;
use sqlly_lang::sqlmodel::DatabaseType;

use crate::query::QueryEvent;
use crate::services::Services;

const SIMULATION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteSimulationResult {
    pub supported: bool,
    pub rolled_back: bool,
    pub affected_rows: Option<u64>,
    pub error: Option<String>,
    pub sample_columns: Vec<String>,
    pub sample_rows: Vec<Vec<String>>,
    pub notes: Vec<String>,
    pub duration_ms: u64,
}

/// Whether `db_type` supports transactional dry-run write simulation.
pub fn supports_dry_run(db_type: DatabaseType) -> bool {
    matches!(
        db_type,
        DatabaseType::Postgres
            | DatabaseType::CockroachDb
            | DatabaseType::AmazonAuroraPostgres
            | DatabaseType::AmazonRdsPostgres
            | DatabaseType::AzurePostgresFlexible
            | DatabaseType::CloudSqlPostgres
            | DatabaseType::Neon
            | DatabaseType::Supabase
            | DatabaseType::YugabyteDb
            | DatabaseType::SqlServer
            | DatabaseType::AzureSqlDatabase
            | DatabaseType::MySql
            | DatabaseType::MariaDb
            | DatabaseType::AmazonAurora
            | DatabaseType::AmazonRds
            | DatabaseType::AzureMySqlFlexible
            | DatabaseType::CloudSqlMySql
            | DatabaseType::Sqlite
            | DatabaseType::DuckDb
    )
}

fn is_mysql_family(db_type: DatabaseType) -> bool {
    matches!(
        db_type,
        DatabaseType::MySql
            | DatabaseType::MariaDb
            | DatabaseType::AmazonAurora
            | DatabaseType::AmazonRds
            | DatabaseType::AzureMySqlFlexible
            | DatabaseType::CloudSqlMySql
    )
}

fn is_mssql_family(db_type: DatabaseType) -> bool {
    matches!(
        db_type,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
    )
}

/// Validate `sql` and wrap it in a dialect-specific transaction that always
/// ends with `ROLLBACK`.
pub fn build_dry_run_batch(sql: &str, db_type: DatabaseType) -> Result<String, String> {
    if !supports_dry_run(db_type) {
        return Err(format!(
            "Dry-run write simulation is not supported for engine `{db_type:?}`."
        ));
    }

    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err("SQL statement is empty.".into());
    }

    if !is_single_statement_for(db_type, trimmed) {
        return Err(
            "Dry-run simulation accepts exactly one DML statement at a time (no multi-statement batches)."
                .into(),
        );
    }

    let words = extract_sql_words(trimmed);
    if words.is_empty() {
        return Err("SQL statement contains no executable tokens.".into());
    }

    // Reject explicit transaction control anywhere in the statement.
    for (idx, word) in words.iter().enumerate() {
        match word.as_str() {
            "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "BEGIN" => {
                return Err(format!(
                    "Statement contains transaction control keyword `{word}`, which is disallowed in dry-run simulation."
                ));
            }
            "START" if words.get(idx + 1).map(String::as_str) == Some("TRANSACTION") => {
                return Err(
                    "Statement contains `START TRANSACTION`, which is disallowed in dry-run simulation."
                        .into(),
                );
            }
            _ => {}
        }
    }

    let lead = words[0].as_str();

    // MySQL/MariaDB implicitly commits on DDL statements! Never wrap them.
    const IMPLICIT_COMMIT_DDL: &[&str] = &[
        "CREATE", "ALTER", "DROP", "TRUNCATE", "RENAME", "LOCK", "UNLOCK", "GRANT", "REVOKE",
        "ANALYZE", "OPTIMIZE", "REPAIR",
    ];
    if IMPLICIT_COMMIT_DDL.contains(&lead) {
        if is_mysql_family(db_type) {
            return Err(format!(
                "`{lead}` causes an implicit COMMIT in MySQL/MariaDB and cannot be safely rolled back in a dry-run simulation."
            ));
        }
        return Err(format!(
            "`{lead}` is DDL, not a DML write (`INSERT`/`UPDATE`/`DELETE`/`MERGE`), and is refused by dry-run write simulation."
        ));
    }

    // Ensure the statement is DML (`INSERT`, `UPDATE`, `DELETE`, `MERGE`, or `WITH ... <dml>`).
    let is_dml = matches!(lead, "INSERT" | "UPDATE" | "DELETE" | "MERGE")
        || (lead == "WITH"
            && words
                .iter()
                .any(|w| matches!(w.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE")));

    if !is_dml {
        return Err(format!(
            "Dry-run simulation only wraps DML writes (`INSERT`, `UPDATE`, `DELETE`, `MERGE`); got `{lead}`."
        ));
    }

    let stmt = trimmed.trim_end_matches(';').trim_end();

    if is_mssql_family(db_type) {
        Ok(format!(
            "SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n{stmt};\nSELECT @@ROWCOUNT AS affected_rows;\nROLLBACK TRANSACTION;"
        ))
    } else if is_mysql_family(db_type) {
        Ok(format!(
            "START TRANSACTION;\n{stmt};\nSELECT ROW_COUNT() AS affected_rows;\nROLLBACK;"
        ))
    } else {
        // Postgres, CockroachDB, SQLite, DuckDB
        Ok(format!("BEGIN;\n{stmt};\nROLLBACK;"))
    }
}

/// Execute `sql` inside a rolled-back transaction against `profile` using
/// `services.queries`, with a 10-second timeout.
///
/// Callers must never invoke this on a production connection.
pub async fn simulate_write(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    max_sample_rows: usize,
) -> WriteSimulationResult {
    let started = Instant::now();

    if !supports_dry_run(profile.database_type) {
        return WriteSimulationResult {
            supported: false,
            rolled_back: false,
            affected_rows: None,
            error: Some(format!(
                "Dry-run write simulation is not supported for engine `{:?}`.",
                profile.database_type
            )),
            sample_columns: Vec::new(),
            sample_rows: Vec::new(),
            notes: Vec::new(),
            duration_ms: started.elapsed().as_millis() as u64,
        };
    }

    let batch = match build_dry_run_batch(sql, profile.database_type) {
        Ok(b) => b,
        Err(err) => {
            return WriteSimulationResult {
                supported: true,
                rolled_back: false,
                affected_rows: None,
                error: Some(err),
                sample_columns: Vec::new(),
                sample_rows: Vec::new(),
                notes: Vec::new(),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
    };

    let mut sim_profile = profile.clone();
    sim_profile.enforce_read_only = false;
    sim_profile.block_all_but_select = false;

    let exec_res = tokio::time::timeout(
        SIMULATION_TIMEOUT,
        services.queries.execute(&sim_profile, &batch, 256),
    )
    .await;

    let handle = match exec_res {
        Ok(Ok(h)) => h,
        Ok(Err(err)) => {
            return WriteSimulationResult {
                supported: true,
                rolled_back: true,
                affected_rows: None,
                error: Some(err.to_string()),
                sample_columns: Vec::new(),
                sample_rows: Vec::new(),
                notes: vec!["Statement failed before commit; no changes persisted.".into()],
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
        Err(_) => {
            return WriteSimulationResult {
                supported: true,
                rolled_back: true,
                affected_rows: None,
                error: Some("Dry-run simulation timed out after 10s.".into()),
                sample_columns: Vec::new(),
                sample_rows: Vec::new(),
                notes: vec!["Connection closed without committing.".into()],
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
    };

    let task_id = handle.task_id.clone();
    let mut events = handle.events;

    let mut current_cols: Vec<String> = Vec::new();
    let mut sample_columns: Vec<String> = Vec::new();
    let mut sample_rows: Vec<Vec<String>> = Vec::new();
    let mut returned_row_total: u64 = 0;
    let mut explicit_affected: Option<u64> = None;
    let mut row_counts: Vec<u64> = Vec::new();
    let mut error: Option<String> = None;
    let mut notes: Vec<String> = Vec::new();

    let drain = tokio::time::timeout(SIMULATION_TIMEOUT, async {
        while let Some(event) = events.recv().await {
            match event {
                QueryEvent::ResultSet { columns, .. } => {
                    current_cols = columns.into_iter().map(|c| c.name).collect();
                }
                QueryEvent::Rows { rows, .. } => {
                    let is_affected_set = current_cols.len() == 1
                        && current_cols[0].eq_ignore_ascii_case("affected_rows");
                    if is_affected_set {
                        if let Some(first_row) = rows.first()
                            && let Some(cell) = first_row.first()
                        {
                            explicit_affected = cell_to_u64(cell);
                        }
                    } else {
                        if sample_columns.is_empty() {
                            sample_columns = current_cols.clone();
                        }
                        for row in rows {
                            returned_row_total += 1;
                            if sample_rows.len() < max_sample_rows {
                                sample_rows.push(row.iter().map(cell_to_string).collect());
                            }
                        }
                    }
                }
                QueryEvent::RowCount { rows_affected, .. } => {
                    row_counts.push(rows_affected);
                }
                QueryEvent::Error { message } => {
                    error = Some(message);
                    break;
                }
                QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
                _ => {}
            }
        }
    })
    .await;

    if drain.is_err() {
        let _ = services.queries.cancel(&task_id).await;
        error = Some("Dry-run simulation timed out after 10s; transaction rolled back.".into());
    }

    let affected_rows = if error.is_some() {
        None
    } else if let Some(n) = explicit_affected {
        Some(n)
    } else if returned_row_total > 0 {
        Some(returned_row_total)
    } else {
        // `BEGIN` and `ROLLBACK` both report 0 affected rows, so the maximum
        // across all RowCount events in the batch is the DML statement's exact count.
        row_counts.iter().copied().max()
    };

    if error.is_none() {
        notes.push(
            "Transaction executed and rolled back cleanly; database state is unchanged.".into(),
        );
        if returned_row_total > sample_rows.len() as u64 {
            notes.push(format!(
                "Sample output truncated to {} of {} returned rows.",
                sample_rows.len(),
                returned_row_total
            ));
        }
    } else {
        notes.push(
            "Statement errored inside rolled-back transaction; database state is unchanged.".into(),
        );
    }

    WriteSimulationResult {
        supported: true,
        rolled_back: true,
        affected_rows,
        error,
        sample_columns,
        sample_rows,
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
        if res.rolled_back { "yes" } else { "no" },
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

/// Extract uppercased identifier/keyword words outside string literals and
/// `--` / `/* */` comments.
fn extract_sql_words(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut words = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            words.push(sql[start..i].to_ascii_uppercase());
        } else {
            i += 1;
        }
    }

    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn sqlite_profile(path: &std::path::Path) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "sim-test",
            path.to_string_lossy().as_ref(),
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::Sqlite;
        profile
    }

    #[test]
    fn supports_dry_run_matches_transactional_engines() {
        for db in [
            DatabaseType::Postgres,
            DatabaseType::CockroachDb,
            DatabaseType::SqlServer,
            DatabaseType::AzureSqlDatabase,
            DatabaseType::MySql,
            DatabaseType::MariaDb,
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
        ] {
            assert!(supports_dry_run(db), "expected dry-run support for {db:?}");
        }
        assert!(!supports_dry_run(DatabaseType::ClickHouse));
        assert!(!supports_dry_run(DatabaseType::Redis));
        assert!(!supports_dry_run(DatabaseType::Kusto));
    }

    #[test]
    fn build_dry_run_batch_wraps_per_dialect_and_rejects_unsafe_input() {
        let pg = build_dry_run_batch(
            "UPDATE users SET active = false WHERE id = 1;",
            DatabaseType::Postgres,
        )
        .unwrap();
        assert!(pg.starts_with("BEGIN;\n"));
        assert!(pg.ends_with("\nROLLBACK;"));

        let mssql =
            build_dry_run_batch("DELETE FROM users WHERE id = 1", DatabaseType::SqlServer).unwrap();
        assert!(mssql.contains("SET XACT_ABORT ON;"));
        assert!(mssql.contains("SELECT @@ROWCOUNT AS affected_rows;"));
        assert!(mssql.ends_with("ROLLBACK TRANSACTION;"));

        let mysql =
            build_dry_run_batch("INSERT INTO users (id) VALUES (1)", DatabaseType::MySql).unwrap();
        assert!(mysql.starts_with("START TRANSACTION;"));
        assert!(mysql.contains("SELECT ROW_COUNT() AS affected_rows;"));
        assert!(mysql.ends_with("ROLLBACK;"));

        // Rejects transaction control
        assert!(
            build_dry_run_batch("BEGIN; UPDATE t SET x = 1; COMMIT;", DatabaseType::Postgres)
                .is_err()
        );
        assert!(
            build_dry_run_batch("UPDATE t SET x = 1; ROLLBACK;", DatabaseType::Postgres).is_err()
        );

        // Rejects MySQL implicit-commit DDL
        let ddl_err = build_dry_run_batch("DROP TABLE users", DatabaseType::MySql).unwrap_err();
        assert!(ddl_err.contains("implicit COMMIT"));
        assert!(
            build_dry_run_batch("ALTER TABLE users ADD COLUMN x INT", DatabaseType::MariaDb)
                .is_err()
        );
        assert!(build_dry_run_batch("TRUNCATE TABLE users", DatabaseType::MySql).is_err());

        // Rejects SELECT
        assert!(build_dry_run_batch("SELECT * FROM users", DatabaseType::Postgres).is_err());
    }

    #[tokio::test]
    async fn simulate_write_on_real_sqlite_reports_counts_errors_and_leaves_table_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("simulate.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE items (
                    id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL UNIQUE,
                    qty INTEGER NOT NULL CHECK (qty >= 0)
                );
                INSERT INTO items (id, name, qty) VALUES (1, 'apple', 10), (2, 'pear', 20);",
            )
            .unwrap();
        }

        let services = Services::new();
        let profile = sqlite_profile(&db_path);

        // 1. INSERT dry-run
        let ins = simulate_write(
            &services,
            &profile,
            "INSERT INTO items (id, name, qty) VALUES (3, 'plum', 5), (4, 'fig', 8)",
            10,
        )
        .await;
        assert!(ins.supported);
        assert!(ins.rolled_back);
        assert_eq!(ins.error, None);
        assert_eq!(ins.affected_rows, Some(2));

        // 2. UPDATE with RETURNING * dry-run
        let upd = simulate_write(
            &services,
            &profile,
            "UPDATE items SET qty = qty + 1 WHERE id <= 2 RETURNING id, name, qty",
            10,
        )
        .await;
        assert!(upd.rolled_back);
        assert_eq!(upd.error, None);
        assert_eq!(upd.affected_rows, Some(2));
        assert_eq!(upd.sample_columns, vec!["id", "name", "qty"]);
        assert_eq!(upd.sample_rows.len(), 2);
        assert_eq!(upd.sample_rows[0], vec!["1", "apple", "11"]);

        // 3. DELETE dry-run
        let del = simulate_write(&services, &profile, "DELETE FROM items WHERE id = 2", 10).await;
        assert!(del.rolled_back);
        assert_eq!(del.error, None);
        assert_eq!(del.affected_rows, Some(1));

        // 4. Constraint violation returns error cleanly
        let viol = simulate_write(
            &services,
            &profile,
            "INSERT INTO items (id, name, qty) VALUES (99, 'apple', -5)",
            10,
        )
        .await;
        assert!(viol.rolled_back);
        assert!(viol.error.is_some());
        assert_eq!(viol.affected_rows, None);

        // 5. Verify the SQLite table is 100% UNCHANGED!
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT id, name, qty FROM items ORDER BY id")
            .unwrap();
        let rows: Vec<(i64, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rows,
            vec![(1, "apple".to_string(), 10), (2, "pear".to_string(), 20),]
        );

        let md = format_simulation_markdown(&upd).replace("\r\n", "\n");
        assert!(md.contains("# Write Simulation (Dry-Run)"));
        assert!(md.contains("**Affected rows:** 2"));
        assert!(md.contains("| 1 | apple | 11 |"));
    }
}
