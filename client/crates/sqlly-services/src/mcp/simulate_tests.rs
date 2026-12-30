use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlly_core::{ResultColumn, SecretProvider, SecretRef};
use tokio::sync::mpsc;

use super::*;
use crate::query::{QueryExecutor, QueryHandle};

fn profile_on(engine: DatabaseType, server: &str) -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: String::new(),
    };
    let mut profile = ConnectionProfile::sql_login("sim-test", server, "", secret);
    profile.database_type = engine;
    profile
}

/// How the server ends the trial run.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ends {
    Well,
    WithError,
    AtOnce,
    ConnectionLost,
    Stopped,
    /// Without the last row, or with one that shows an open transaction.
    WithoutLastRow,
    StillOpen,
}

/// Answers what kind of server it is, and notes everything else it is sent.
struct Server {
    kind: Option<&'static str>,
    ends: Ends,
    sent: Mutex<Vec<String>>,
    /// The lane of everything it is sent.
    lanes: Mutex<Vec<String>>,
}

#[async_trait]
impl QueryExecutor for Server {
    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> sqlly_core::StudioResult<QueryHandle> {
        let lane = session.unwrap_or("shared").to_string();
        self.lanes.lock().unwrap().push(lane);
        self.execute(profile, sql, row_buffer).await
    }

    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        _: usize,
    ) -> sqlly_core::StudioResult<QueryHandle> {
        let asks_kind = sql.contains("server_kind");
        // As the drivers do.
        let sql = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql)?;
        if !asks_kind {
            self.sent.lock().unwrap().push(sql);
            if self.ends == Ends::AtOnce {
                return Err(sqlly_core::StudioError::Other("no answer".into()));
            }
        }
        let (tx, events) = mpsc::channel(8);
        let columns = vec![ResultColumn {
            name: "server_kind".into(),
            data_type: "text".into(),
            nullable: false,
        }];
        let last = match self.ends {
            _ if asks_kind => Some(QueryEvent::Completed { elapsed_ms: 1 }),
            Ends::Well | Ends::WithoutLastRow | Ends::StillOpen => {
                Some(QueryEvent::Completed { elapsed_ms: 1 })
            }
            Ends::WithError => Some(QueryEvent::Error {
                message: "ROLLBACK failed".into(),
            }),
            Ends::Stopped => Some(QueryEvent::Cancelled),
            Ends::ConnectionLost | Ends::AtOnce => None,
        };
        let kind = self.kind.filter(|_| asks_kind);
        let open = match self.ends {
            _ if asks_kind || profile.database_type.connection_kind() != ConnectionKind::Tds => {
                None
            }
            Ends::Well => Some(0),
            Ends::StillOpen => Some(1),
            _ => None,
        };
        tokio::spawn(async move {
            if let Some(kind) = kind {
                let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                let rows = vec![vec![CellValue::String(kind.into())]];
                let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
            }
            if let Some(open) = open {
                let columns = vec![ResultColumn {
                    name: OPEN_TRANSACTIONS.into(),
                    data_type: "int".into(),
                    nullable: true,
                }];
                let _ = tx.send(QueryEvent::ResultSet { index: 1, columns }).await;
                let rows = vec![vec![CellValue::I64(open)]];
                let _ = tx.send(QueryEvent::Rows { index: 1, rows }).await;
            }
            if let Some(last) = last {
                let _ = tx.send(last).await;
            }
        });
        Ok(QueryHandle {
            task_id: "trial".into(),
            events,
        })
    }

    async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
        Ok(())
    }
}

const PLAIN_POSTGRES: &str =
    "PostgreSQL 16.4 (Debian 16.4-1.pgdg120+1) on x86_64-pc-linux-gnu, compiled by gcc, 64-bit";

fn kind_of(engine: DatabaseType) -> Option<&'static str> {
    match engine {
        DatabaseType::SqlServer => Some("3"),
        DatabaseType::AzureSqlDatabase => Some("5"),
        _ => Some(PLAIN_POSTGRES),
    }
}

async fn tried(
    engine: DatabaseType,
    kind: Option<&'static str>,
    ends: Ends,
    sql: &str,
) -> (WriteSimulationResult, Vec<String>) {
    let (out, sent, _) = tried_on(&profile_on(engine, "db.example"), kind, ends, sql).await;
    (out, sent)
}

async fn tried_on(
    profile: &ConnectionProfile,
    kind: Option<&'static str>,
    ends: Ends,
    sql: &str,
) -> (WriteSimulationResult, Vec<String>, Vec<String>) {
    let server = Arc::new(Server {
        kind,
        ends,
        sent: Mutex::default(),
        lanes: Mutex::default(),
    });
    let mut services = crate::remote::unavailable_services("test");
    services.queries = server.clone();
    let out = simulate_write(&services, profile, sql, 5).await;
    let sent = server.sent.lock().unwrap().clone();
    let lanes = server.lanes.lock().unwrap().clone();
    (out, sent, lanes)
}

fn assert_refused(out: &WriteSimulationResult, sent: &[String], what: &str) {
    assert!(sent.is_empty(), "{what}: {sent:?}");
    assert!(!out.supported && !out.rolled_back, "{what}: {out:?}");
    let why = out.error.as_deref().unwrap_or_default();
    assert!(why.contains("Nothing was run"), "{what}: {why}");
    assert!(why.contains("propose_write"), "{what}: {why}");
}

#[tokio::test]
async fn a_trial_run_is_only_for_databases_whose_rollback_is_relied_on() {
    let runs = [
        DatabaseType::Postgres,
        DatabaseType::AmazonAuroraPostgres,
        DatabaseType::AmazonRdsPostgres,
        DatabaseType::AzurePostgresFlexible,
        DatabaseType::CloudSqlPostgres,
        DatabaseType::Neon,
        DatabaseType::Supabase,
        DatabaseType::SqlServer,
        DatabaseType::AzureSqlDatabase,
        DatabaseType::Sqlite,
    ];
    for engine in DatabaseType::ALL {
        let sql = "UPDATE t SET x = 1 WHERE id = 2";
        let (out, sent) = tried(engine, kind_of(engine), Ends::Well, sql).await;
        assert_eq!(
            supports_dry_run(engine),
            runs.contains(&engine),
            "{engine:?}"
        );
        if runs.contains(&engine) {
            assert_eq!(sent.len(), 1, "{engine:?}: {out:?}");
            assert!(out.supported && out.rolled_back, "{engine:?}: {out:?}");
        } else {
            assert_refused(&out, &sent, &format!("{engine:?}"));
        }
    }
}

#[tokio::test]
async fn a_server_of_another_kind_gets_no_trial_run() {
    let pg = DatabaseType::Postgres;
    let ms = DatabaseType::SqlServer;
    for (engine, kind) in [
        (pg, Some("CockroachDB CCL v24.1.0 (x86_64-pc-linux-gnu)")),
        (
            pg,
            Some("PostgreSQL 11.2-YB-2.20.1.0-b0 on x86_64, compiled by clang"),
        ),
        (
            pg,
            Some("PostgreSQL 12.12 (Greenplum Database 7.0.0 build) on x86_64"),
        ),
        (
            pg,
            Some("PostgreSQL 8.0.2 on i686-pc-linux-gnu, compiled by GCC, Redshift 1.0"),
        ),
        (pg, Some("something else")),
        (pg, None),
        (ms, Some("6")),
        (ms, Some("11")),
        (ms, Some("something else")),
        (ms, None),
    ] {
        let sql = "UPDATE t SET x = 1 WHERE id = 2";
        let (out, sent) = tried(engine, kind, Ends::Well, sql).await;
        assert_refused(&out, &sent, &format!("{engine:?} {kind:?}"));
    }
}

#[tokio::test]
async fn only_one_plain_change_gets_a_trial_run() {
    for engine in [
        DatabaseType::Postgres,
        DatabaseType::SqlServer,
        DatabaseType::Sqlite,
    ] {
        for sql in [
            "",
            "SELECT * FROM t",
            "DROP TABLE t",
            "TRUNCATE TABLE t",
            "EXEC some_procedure",
            "CALL some_procedure()",
            "UPDATE t SET a = 1; UPDATE u SET a = 1",
        ] {
            let (out, sent) = tried(engine, kind_of(engine), Ends::Well, sql).await;
            assert_refused(&out, &sent, &format!("{engine:?} {sql}"));
        }
    }
}

#[tokio::test]
async fn ordinary_changes_still_get_a_trial_run() {
    let pg = DatabaseType::Postgres;
    let ms = DatabaseType::SqlServer;
    let lite = DatabaseType::Sqlite;
    let every = [
        "INSERT INTO t (a, b) VALUES (1, 'EXEC x'), (2, 'nextval(1)')",
        "INSERT INTO t SELECT a, COUNT(*) FROM u GROUP BY a HAVING COUNT(*) > 1",
        "UPDATE t SET a = COALESCE(b, 0) + 1 WHERE id IN (SELECT id FROM u) AND (b = 1 OR c = 2)",
        "UPDATE t SET a = CASE WHEN (b > 1) THEN (2) ELSE (3) END /* CALL x() */",
        "DELETE FROM t WHERE id = 1;",
        "DELETE FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.id)",
        "WITH x AS (SELECT id FROM u) DELETE FROM t WHERE id IN (SELECT id FROM x)",
    ];
    let own = [
        (
            ms,
            "INSERT INTO [dbo].[order lines] ([a], [open]) VALUES (1, GETDATE())",
        ),
        (
            ms,
            "INSERT INTO shop.dbo.t (a) OUTPUT inserted.id VALUES (CAST(1 AS varchar(10)))",
        ),
        (
            ms,
            "UPDATE TOP (5) t SET a = CONVERT(decimal(10, 2), b) OUTPUT deleted.a",
        ),
        (
            ms,
            "UPDATE t SET a = 1 FROM t WITH (UPDLOCK) JOIN u ON u.id = t.id",
        ),
        (
            ms,
            "MERGE INTO t USING u ON (t.id = u.id) WHEN MATCHED THEN UPDATE SET a = u.a WHEN NOT MATCHED THEN INSERT (id, a) VALUES (u.id, u.a);",
        ),
        (
            pg,
            "INSERT INTO app.t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET b = excluded.b RETURNING id",
        ),
        (
            pg,
            "INSERT INTO \"T\" (a) VALUES (now()), ('1'::varchar(10))",
        ),
        (
            pg,
            "UPDATE t SET a = v.b FROM (VALUES (1, 2)) AS v (id, b) WHERE t.id = v.id",
        ),
        (
            pg,
            "UPDATE t SET a = COUNT(*) FILTER (WHERE x) OVER (PARTITION BY b)",
        ),
        (
            pg,
            "UPDATE jobs SET state = 'taken' WHERE id = (SELECT id FROM jobs WHERE state = 'new' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id",
        ),
        (
            pg,
            "DELETE FROM jobs WHERE id IN (SELECT j.id FROM jobs AS j FOR NO KEY UPDATE OF j NOWAIT)",
        ),
        (
            pg,
            "WITH x AS (SELECT id FROM jobs FOR UPDATE) UPDATE jobs SET a = 1 WHERE id IN (SELECT id FROM x)",
        ),
        (
            ms,
            "UPDATE t SET [use] = 1, [if] = 2, \"return\" = 3 OPTION (MAXDOP 1)",
        ),
        (
            ms,
            "DELETE FROM t WHERE a = 1 OPTION (RECOMPILE, USE HINT ('DISABLE_BATCH_MODE_ADAPTIVE_JOINS'))",
        ),
        (
            ms,
            "INSERT INTO t (a) SELECT x.a FROM u CROSS APPLY (SELECT TOP (1) a FROM v WHERE v.id = u.id) AS x OUTER APPLY (SELECT 1 AS b) AS y",
        ),
        (
            pg,
            "INSERT INTO t (a) SELECT x.a FROM u CROSS JOIN LATERAL (SELECT a FROM v WHERE v.id = u.id LIMIT 1) AS x",
        ),
        (pg, "UPDATE t SET use = 1, return = 2, throw = 3"),
        (lite, "UPDATE t SET use = 1"),
        (
            lite,
            "INSERT OR REPLACE INTO t (a) VALUES (datetime('now'))",
        ),
    ];
    let every = every
        .into_iter()
        .flat_map(|sql| [ms, pg, lite].map(|engine| (engine, sql)));
    let mut refused = Vec::new();
    for (engine, sql) in every.chain(own) {
        let (out, sent) = tried(engine, kind_of(engine), Ends::Well, sql).await;
        if let Some(why) = out.error {
            refused.push(format!("{engine:?} {sql}: {why}"));
            continue;
        }
        assert_eq!(sent.len(), 1, "{engine:?} {sql}");
        assert!(sent[0].contains(sql.trim_end_matches(';')), "{}", sent[0]);
        assert!(sent[0].contains("ROLLBACK"), "{}", sent[0]);
        assert!(out.rolled_back, "{engine:?} {sql}");
    }
    assert!(refused.is_empty(), "{refused:#?}");
}

#[tokio::test]
async fn a_trial_run_keeps_to_the_rules_of_the_connection() {
    let sql = "UPDATE t SET x = 1 WHERE id = 2";
    for engine in [
        DatabaseType::Postgres,
        DatabaseType::SqlServer,
        DatabaseType::Sqlite,
    ] {
        let mut profile = profile_on(engine, "db.example");
        profile.require_approved_changes = true;
        let (out, sent, lanes) = tried_on(&profile, kind_of(engine), Ends::Well, sql).await;
        assert_refused(&out, &sent, &format!("{engine:?}"));
        assert!(lanes.is_empty(), "{engine:?}: {lanes:?}");

        // The trial run brings its own rollback, and needs no second one.
        let mut profile = profile_on(engine, "db.example");
        profile.auto_wrap_rollback = true;
        let (out, sent, _) = tried_on(&profile, kind_of(engine), Ends::Well, sql).await;
        assert!(out.supported && out.rolled_back, "{engine:?}: {out:?}");
        assert_eq!(sent.len(), 1, "{engine:?}");
        let rollbacks = sent[0].matches("ROLLBACK").count();
        assert_eq!(rollbacks, 1, "{engine:?}: {}", sent[0]);
    }
}

/// On SQL Server the batch reports at its end whether a transaction is open.
#[tokio::test]
async fn a_trial_run_is_rolled_back_only_if_the_server_reports_it() {
    let sql = "DELETE FROM t WHERE id = 1";
    for ends in [Ends::WithoutLastRow, Ends::StillOpen] {
        let engine = DatabaseType::SqlServer;
        let (out, sent) = tried(engine, kind_of(engine), ends, sql).await;
        assert_eq!(sent.len(), 1, "{ends:?}");
        assert!(out.supported && !out.rolled_back, "{ends:?}: {out:?}");
        let text = format_simulation_markdown(&out);
        assert!(text.contains("could not confirm"), "{ends:?}: {text}");
    }
    // The report is not a row of the change.
    let engine = DatabaseType::SqlServer;
    let (out, _) = tried(engine, kind_of(engine), Ends::Well, sql).await;
    assert!(out.rolled_back && out.sample_columns.is_empty(), "{out:?}");
}

#[tokio::test]
async fn a_trial_run_has_a_session_of_its_own() {
    let mut seen = std::collections::HashSet::new();
    for ends in [Ends::Well, Ends::WithError] {
        let profile = profile_on(DatabaseType::Postgres, "db.example");
        let sql = "DELETE FROM t WHERE id = 1";
        let (_, _, lanes) = tried_on(&profile, Some(PLAIN_POSTGRES), ends, sql).await;
        assert_eq!(lanes.len(), 2, "{lanes:?}");
        for lane in lanes {
            assert!(
                lane.starts_with(crate::query::EPHEMERAL_LANE_PREFIX),
                "{lane}"
            );
            assert!(seen.insert(lane.clone()), "{lane}");
        }
    }
}

#[tokio::test]
async fn a_trial_run_says_what_a_rollback_leaves() {
    for engine in [DatabaseType::Postgres, DatabaseType::SqlServer] {
        for ends in [
            Ends::Well,
            Ends::WithError,
            Ends::AtOnce,
            Ends::ConnectionLost,
            Ends::Stopped,
        ] {
            let sql = "DELETE FROM t WHERE id = 1";
            let (out, sent) = tried(engine, kind_of(engine), ends, sql).await;
            assert_eq!(sent.len(), 1, "{engine:?} {ends:?}");
            let text = format_simulation_markdown(&out);
            for claim in ["unchanged", "no changes", "without committing"] {
                assert!(!text.contains(claim), "{engine:?} {ends:?}: {text}");
            }
            let well = ends == Ends::Well;
            assert_eq!(out.rolled_back, well, "{engine:?} {ends:?}");
            assert_eq!(out.error.is_none(), well, "{engine:?} {ends:?}");
            let says = if well {
                "Triggers, sequences and automatic numbering may still have had an effect"
            } else {
                "could not confirm"
            };
            assert!(text.contains(says), "{engine:?} {ends:?}: {text}");
        }
    }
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
    let profile = profile_on(DatabaseType::Sqlite, db_path.to_string_lossy().as_ref());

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
    assert!(!viol.rolled_back);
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

/// SQL Server as the app sees a short batch: results and rows come over two
/// channels, so every result can be announced before the first row.
struct AnnouncesFirst {
    /// The column and the values of the change's own `OUTPUT`.
    output: Option<(&'static str, Vec<i64>)>,
    affected: i64,
    open: i64,
    /// PostgreSQL instead: the driver counts this many rows, and there are no
    /// results at the end of the batch.
    counted: Option<u64>,
}

#[async_trait]
impl QueryExecutor for AnnouncesFirst {
    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        _: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> sqlly_core::StudioResult<QueryHandle> {
        self.execute(profile, sql, row_buffer).await
    }

    async fn execute(
        &self,
        _: &ConnectionProfile,
        sql: &str,
        _: usize,
    ) -> sqlly_core::StudioResult<QueryHandle> {
        let mut results = Vec::new();
        if sql.contains("server_kind") {
            let kind = self.counted.map_or("3", |_| PLAIN_POSTGRES);
            results.push(("server_kind", vec![CellValue::String(kind.into())]));
        } else {
            if let Some((name, values)) = &self.output {
                results.push((*name, values.iter().copied().map(CellValue::I64).collect()));
            }
            if self.counted.is_none() {
                results.push(("affected_rows", vec![CellValue::I64(self.affected)]));
                results.push((OPEN_TRANSACTIONS, vec![CellValue::I64(self.open)]));
            }
        }
        let (tx, events) = mpsc::channel(32);
        for (index, (name, _)) in results.iter().enumerate() {
            let columns = vec![ResultColumn {
                name: (*name).into(),
                data_type: "int".into(),
                nullable: true,
            }];
            let _ = tx.send(QueryEvent::ResultSet { index, columns }).await;
        }
        for (index, (_, values)) in results.into_iter().enumerate() {
            for value in values {
                let rows = vec![vec![value]];
                let _ = tx.send(QueryEvent::Rows { index, rows }).await;
            }
        }
        if let Some(rows_affected) = self.counted {
            let event = QueryEvent::RowCount {
                index: 0,
                rows_affected,
            };
            let _ = tx.send(event).await;
        }
        let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
        Ok(QueryHandle {
            task_id: "trial".into(),
            events,
        })
    }

    async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn rows_belong_to_their_result_whatever_was_announced_since() {
    let profile = profile_on(DatabaseType::SqlServer, "db.example");
    let sql = "UPDATE t SET x = 1 WHERE id > 40";
    let mut wrong = Vec::new();
    for ids in [vec![], vec![41], vec![41, 42, 43]] {
        let affected = ids.len() as i64;
        for output in [
            None,
            Some(("id", ids.clone())),
            Some(("affected_rows", ids.clone())),
        ] {
            for open in [0, 1] {
                let mut services = crate::remote::unavailable_services("test");
                services.queries = Arc::new(AnnouncesFirst {
                    output: output.clone(),
                    affected,
                    open,
                    counted: None,
                });
                let out = simulate_write(&services, &profile, sql, 5).await;
                let shown: Vec<Vec<String>> = output
                    .iter()
                    .flat_map(|(_, ids)| ids.iter().map(|id| vec![id.to_string()]))
                    .collect();
                let counted = (open == 0).then_some(affected as u64);
                if out.rolled_back != (open == 0)
                    || (open == 0 && out.affected_rows != counted)
                    || out.sample_rows != shown
                {
                    wrong.push(format!("{output:?}, {affected} rows, open {open}: {out:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Of a large result the app forwards only a part.
#[tokio::test]
async fn the_number_of_rows_is_the_one_the_server_counted() {
    let profile = profile_on(DatabaseType::Postgres, "db.example");
    let mut services = crate::remote::unavailable_services("test");
    services.queries = Arc::new(AnnouncesFirst {
        output: Some(("id", (1..=7).collect())),
        affected: 0,
        open: 0,
        counted: Some(60_000),
    });
    let sql = "UPDATE t SET x = 1 RETURNING id";
    let out = simulate_write(&services, &profile, sql, 5).await;
    assert!(out.rolled_back, "{out:?}");
    assert_eq!(out.affected_rows, Some(60_000));
    assert_eq!(out.sample_rows.len(), 5);
    let note = "Sample output truncated to 5 of 60000 returned rows.";
    assert!(out.notes.iter().any(|n| n == note), "{:?}", out.notes);
}
