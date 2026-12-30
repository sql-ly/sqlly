//! Stop during Data Transfer, against real servers. Ignored by default. With
//! `SQLLY_CHANGE_LIVE=1` a missing setting or server is a failure; without it
//! nothing is tested, and the test says so.
//!
//! `NICHE_DB_HOST`, `NICHE_DB_PASSWORD` and `{PG,MSSQL,MYSQL,MARIADB}_{PORT,USER}`
//! name disposable servers; only databases created here, whose names start
//! with `safe_data_changes_stop_`, are touched.
#![cfg(not(target_arch = "wasm32"))]

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
    SqlParam, StudioResult,
};
use sqlly_services::data_change::session::{Connector, ProfileConnector};
use sqlly_services::{
    Services,
    transfer::{
        plan::{
            InsertTarget, NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable,
        },
        run::{TransferCancel, TransferProgress, run_transfer},
        sink::{InsertError, Inserted, NativeSink, TransferSink, open_sink},
    },
};

fn profile(db: DatabaseType, prefix: &str, database: &str) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_CHANGE_LIVE").as_deref() != Ok("1") {
        eprintln!("NOT TESTED: SQLLY_CHANGE_LIVE is not 1");
        return None;
    }
    let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: env("NICHE_DB_PASSWORD"),
    };
    let user = env(&format!("{prefix}_USER"));
    let mut profile = ConnectionProfile::sql_login("live", env("NICHE_DB_HOST"), user, secret);
    profile.port = env(&format!("{prefix}_PORT")).parse().unwrap();
    profile.database = Some(database.into());
    profile.database_type = db;
    profile.trust_server_certificate = true;
    // Only the SQL Server container speaks TLS.
    profile.encrypt = db == DatabaseType::SqlServer;
    Some(profile)
}

async fn batch(at: &ConnectionProfile, sql: &str) {
    let session = ProfileConnector(at.clone()).open().await;
    let mut session = session.unwrap_or_else(|e| panic!("no server on port {}: {e}", at.port));
    let done = session.batch(sql).await;
    done.unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn ids(at: &ConnectionProfile, table: &str) -> Vec<i64> {
    let mut session = ProfileConnector(at.clone()).open().await.unwrap();
    let sql = format!("SELECT id FROM {table} ORDER BY id");
    let rows = session.query(&sql, &[]).await;
    let rows = rows.unwrap_or_else(|e| panic!("{sql}: {e}"));
    let id = |row: &Vec<CellValue>| match row[0] {
        CellValue::I64(id) => id,
        ref other => panic!("{other:?}"),
    };
    rows.iter().map(id).collect()
}

async fn drop_database(server: &ConnectionProfile, database: &str) {
    assert!(database.starts_with("safe_data_changes_stop_"));
    let sql = match server.database_type.connection_kind() {
        ConnectionKind::PostgresWire => format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"),
        ConnectionKind::Tds => format!(
            "IF DB_ID('{database}') IS NOT NULL BEGIN ALTER DATABASE {database} SET SINGLE_USER \
             WITH ROLLBACK IMMEDIATE; DROP DATABASE {database} END"
        ),
        _ => format!("DROP DATABASE IF EXISTS {database}"),
    };
    batch(server, &sql).await;
}

/// Presses Stop while a statement that starts with one of `verbs` runs on
/// `tb_stop`.
struct StopsAt {
    sink: NativeSink,
    verbs: &'static [&'static str],
    cancel: TransferCancel,
    sent: Vec<String>,
}

impl StopsAt {
    fn sends(&mut self, sql: &str) {
        let verb = self.verbs.iter().any(|verb| sql.starts_with(verb));
        if verb && sql.contains("tb_stop") {
            self.cancel.request();
        }
        self.sent.push(sql.to_string());
    }
}

#[async_trait]
impl TransferSink for StopsAt {
    fn database_type(&self) -> DatabaseType {
        self.sink.database_type()
    }
    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        self.sends(sql);
        self.sink.execute(sql, params).await
    }
    async fn insert(
        &mut self,
        sql: &str,
        params: &[SqlParam],
        target: &InsertTarget,
    ) -> Result<Inserted, InsertError> {
        self.sends(sql);
        self.sink.insert(sql, params, target).await
    }
    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
        self.sink.query(sql).await
    }
    async fn begin(&mut self) -> StudioResult<()> {
        self.sink.begin().await
    }
    async fn commit(&mut self) -> StudioResult<()> {
        self.sink.commit().await
    }
    async fn rollback(&mut self) -> StudioResult<()> {
        self.sink.rollback().await
    }
}

/// Stop while the only table is emptied, and while the second of three is. The
/// source of that table is empty, so no row comes after which Stop would be seen.
async fn stop_keeps_the_rows(db: DatabaseType, prefix: &str, emptying: &str) {
    stop(db, prefix, emptying, None).await;
}

/// With `prepare`, the target tables can't be put back as they were. Stop then
/// comes during the only insert, and the table is finished.
async fn stop(db: DatabaseType, prefix: &str, emptying: &str, prepare: Option<&str>) {
    let finishes = prepare.is_some();
    let database = format!("safe_data_changes_stop_{}", prefix.to_lowercase());
    let (admin, schema) = match db.connection_kind() {
        ConnectionKind::PostgresWire => ("postgres", Some("public")),
        ConnectionKind::Tds => ("master", Some("dbo")),
        _ => ("mysql", None),
    };
    let Some(server) = profile(db, prefix, admin) else {
        return;
    };
    let target = profile(db, prefix, &database).unwrap();
    let cases: [&[(&str, bool)]; 2] = [
        &[("tb_stop", false)],
        &[("ta_done", true), ("tb_stop", false), ("tc_later", true)],
    ];
    for tables in cases {
        drop_database(&server, &database).await;
        batch(&server, &format!("CREATE DATABASE {database}")).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let mut source = ConnectionProfile::sql_login(
            "live",
            path.to_string_lossy().to_string(),
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        source.database_type = DatabaseType::Sqlite;
        let mut plan = TransferPlan {
            source: DatabaseType::Sqlite,
            target: db,
            target_schema: schema.map(Into::into),
            mode: TransferMode::TruncateThenInsert,
            casing: NameCasing::AsIs,
            tables: Vec::new(),
        };
        for (name, filled) in tables {
            let create = format!("CREATE TABLE {name} (id INT NOT NULL PRIMARY KEY)");
            batch(&source, &create).await;
            if *filled || finishes {
                batch(&source, &format!("INSERT INTO {name} VALUES (1)")).await;
            }
            batch(&target, &create).await;
            batch(&target, &format!("INSERT INTO {name} VALUES (8), (9)")).await;
            if let Some(prepare) = prepare {
                batch(&target, &prepare.replace("{table}", name)).await;
            }
            plan.tables.push(TransferTable {
                schema: None,
                name: (*name).into(),
                columns: vec![TransferColumn {
                    name: "id".into(),
                    source_type: "INT".into(),
                    nullable: false,
                    is_identity: false,
                    pk_ordinal: Some(1),
                }],
                depends_on: Vec::new(),
            });
        }

        let cancel = TransferCancel::default();
        let mut sink = StopsAt {
            sink: open_sink(&target).await.unwrap(),
            verbs: match finishes {
                true => &["INSERT"],
                false => &["DELETE", "TRUNCATE"],
            },
            cancel: cancel.clone(),
            sent: Vec::new(),
        };
        let services = Services::new();
        let (tx, mut events) = tokio::sync::mpsc::channel(64);
        let stop = cancel.clone();
        let outcome = run_transfer(&services, &source, &mut sink, &plan, tx, stop).await;
        let sent = std::mem::take(&mut sink.sent);
        drop(sink);
        println!("  {db:?}, {} table(s): {sent:?}", tables.len());
        let expected = |sql: &String| sql.starts_with(emptying) && sql.contains("tb_stop");
        assert!(sent.iter().any(expected), "{db:?}: {sent:?}");
        assert!(cancel.is_requested(), "{db:?}: {sent:?}");
        let stopped = !finishes || tables.len() > 1;
        assert_eq!(outcome.cancelled, stopped, "{db:?}: {outcome:?}");
        assert_eq!(outcome.error, None, "{db:?}");
        let saved: Vec<_> = tables
            .iter()
            .take_while(|(name, _)| match finishes {
                true => *name != "tc_later",
                false => *name != "tb_stop",
            })
            .map(|(name, _)| (name.to_string(), 1))
            .collect();
        assert_eq!(outcome.tables, saved, "{db:?}");
        for (name, _) in tables {
            let done = saved.iter().any(|(saved, _)| saved == name);
            let kept: &[i64] = if done { &[1] } else { &[8, 9] };
            assert_eq!(ids(&target, name).await, kept, "{db:?}: {name}");
        }
        let later = sent.iter().any(|sql| sql.contains("tc_later"));
        assert!(!later, "{db:?}: {sent:?}");
        let mut ends = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let TransferProgress::Finished(end) = event {
                ends.push(end.cancelled);
            }
        }
        assert_eq!(ends, [stopped], "{db:?}");
        let mut warnings = outcome.warnings.iter();
        let said = warnings.any(|w| w.to_string().contains("Stop came"));
        assert_eq!(said, finishes, "{db:?}: {:?}", outcome.warnings);
    }
    drop_database(&server, &database).await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn postgres_keeps_the_rows_after_stop() {
    stop_keeps_the_rows(DatabaseType::Postgres, "PG", "TRUNCATE").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn sql_server_keeps_the_rows_after_stop() {
    stop_keeps_the_rows(DatabaseType::SqlServer, "MSSQL", "TRUNCATE").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mysql_keeps_the_rows_after_stop() {
    stop_keeps_the_rows(DatabaseType::MySql, "MYSQL", "DELETE").await;
}

/// Tables that are emptied with TRUNCATE: one with a delete trigger, whose new
/// rows a rollback takes away, and one that keeps no transactions at all.
const TRUNCATED: [&str; 2] = [
    "CREATE TRIGGER gone_{table} AFTER DELETE ON {table} FOR EACH ROW SET @gone = OLD.id",
    "ALTER TABLE {table} ENGINE=MyISAM",
];

#[tokio::test]
#[ignore = "needs servers"]
async fn mysql_finishes_a_truncated_table_after_stop() {
    for prepare in TRUNCATED {
        stop(DatabaseType::MySql, "MYSQL", "TRUNCATE", Some(prepare)).await;
    }
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mariadb_finishes_a_truncated_table_after_stop() {
    for prepare in TRUNCATED {
        stop(DatabaseType::MariaDb, "MARIADB", "TRUNCATE", Some(prepare)).await;
    }
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mariadb_keeps_the_rows_after_stop() {
    stop_keeps_the_rows(DatabaseType::MariaDb, "MARIADB", "DELETE").await;
}

/// The server ends the transaction itself after a failed conversion. The error
/// is shown, and nothing says that undoing it was unsure.
#[tokio::test]
#[ignore = "needs servers"]
async fn sql_server_undoes_a_failed_conversion_without_a_warning() {
    let database = "safe_data_changes_stop_convert";
    let db = DatabaseType::SqlServer;
    let Some(server) = profile(db, "MSSQL", "master") else {
        return;
    };
    let target = profile(db, "MSSQL", database).unwrap();
    drop_database(&server, database).await;
    batch(&server, &format!("CREATE DATABASE {database}")).await;
    batch(&target, "CREATE TABLE items (id INT NOT NULL)").await;
    batch(&target, "INSERT INTO items VALUES (8), (9)").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: String::new(),
    };
    let mut source = ConnectionProfile::sql_login("live", path.to_string_lossy(), "", secret);
    source.database_type = DatabaseType::Sqlite;
    batch(&source, "CREATE TABLE items (id TEXT NOT NULL)").await;
    batch(&source, "INSERT INTO items VALUES ('no number')").await;
    for mode in [TransferMode::Append, TransferMode::TruncateThenInsert] {
        let plan = TransferPlan {
            source: DatabaseType::Sqlite,
            target: db,
            target_schema: Some("dbo".into()),
            mode,
            casing: NameCasing::AsIs,
            tables: vec![TransferTable {
                schema: None,
                name: "items".into(),
                columns: vec![TransferColumn {
                    name: "id".into(),
                    source_type: "TEXT".into(),
                    nullable: false,
                    is_identity: false,
                    pk_ordinal: None,
                }],
                depends_on: Vec::new(),
            }],
        };
        let mut sink = open_sink(&target).await.unwrap();
        let (tx, _events) = tokio::sync::mpsc::channel(64);
        let stop = TransferCancel::default();
        let outcome = run_transfer(&Services::new(), &source, &mut sink, &plan, tx, stop).await;
        drop(sink);
        println!("  {mode:?}: {outcome:?}");
        let error = outcome.error.expect("an error").to_string();
        assert!(error.contains("onver"), "{mode:?}: {error}");
        let mut warnings = outcome.warnings.iter();
        let unsure = warnings.any(|w| w.to_string().contains("could not confirm"));
        assert!(!unsure, "{mode:?}: {:?}", outcome.warnings);
        assert!(outcome.tables.is_empty(), "{mode:?}");
        assert_eq!(ids(&target, "items").await, [8, 9], "{mode:?}");
    }
    drop_database(&server, database).await;
}
