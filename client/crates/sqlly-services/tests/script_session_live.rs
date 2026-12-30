//! Run SQL File as one transaction, and a MySQL dump restored under another
//! name, against real servers.
//!
//! Each part is opt-in through the variables the other live tests use, and
//! says so when it is skipped: `SQLLY_MYSQL_SERVER` / `_PORT` / `_USER` /
//! `_PASSWORD`, `SQLLY_PG_SERVER` …, `SQLLY_SQL_SERVER` … and
//! `SQLLY_ORACLE_SERVER` … (with `SQLLY_ORACLE_SERVICE`). The logins must be
//! able to create databases and end other sessions; on Oracle, `CREATE TABLE`,
//! `SELECT ANY DICTIONARY` and `ALTER SYSTEM`. Everything is created in
//! databases named `runfile_live_…`, or tables named so on Oracle, and
//! dropped again. `SQLLY_MYSQL_ENGINE=mariadb` runs the MySQL parts against
//! MariaDB and adds a package and a system-versioned table.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::{
    ChunkReader, DefaultQueryExecutor, DumpOptions, ErrorDecision, OnError, QueryEvent,
    QueryExecutor, ScriptCancel, ScriptOutcome, ScriptRunOptions, ScriptTransaction, Services,
    TransactionMode, run_database_dump, run_script,
};
use tokio::sync::mpsc;

fn server(db: DatabaseType) -> Option<ConnectionProfile> {
    let (prefix, port, home) = match db {
        DatabaseType::MySql => ("MYSQL", 3306, "mysql"),
        DatabaseType::Postgres => ("PG", 5432, "postgres"),
        DatabaseType::SqlServer => ("SQL", 1433, "master"),
        _ => ("ORACLE", 1521, "FREEPDB1"),
    };
    let var = |name: &str| std::env::var(format!("SQLLY_{prefix}_{name}")).ok();
    let (Some(host), Some(user)) = (var("SERVER"), var("USER")) else {
        eprintln!("skipping {db:?}: SQLLY_{prefix}_SERVER / _USER not set");
        return None;
    };
    let mut profile = ConnectionProfile::sql_login(
        "script-live",
        host,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: format!("SQLLY_{prefix}_PASSWORD"),
        },
    );
    profile.port = var("PORT").and_then(|p| p.parse().ok()).unwrap_or(port);
    profile.database = Some(var("SERVICE").unwrap_or_else(|| home.into()));
    profile.database_type = match var("ENGINE") {
        Some(engine) if engine.eq_ignore_ascii_case("mariadb") => DatabaseType::MariaDb,
        _ => db,
    };
    profile.encrypt = db == DatabaseType::SqlServer;
    profile.trust_server_certificate = true;
    Some(profile)
}

async fn rows(profile: &ConnectionProfile, sql: &str) -> Vec<Vec<String>> {
    let queries = DefaultQueryExecutor::new();
    let mut events = queries
        .execute(profile, sql, 256)
        .await
        .expect("starts")
        .events;
    let mut out = Vec::new();
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Rows { rows, .. } => out.extend(rows.into_iter().map(|row| {
                row.into_iter()
                    .map(|cell| match cell {
                        CellValue::String(s) => s,
                        CellValue::I64(n) => n.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect()
            })),
            QueryEvent::Error { message } => panic!("{sql}: {message}"),
            _ => {}
        }
    }
    out
}

async fn count(profile: &ConnectionProfile, table: &str) -> String {
    let sql = format!("SELECT CAST(COUNT(*) AS CHAR(9)) AS n FROM {table}");
    rows(profile, &sql).await[0][0].trim().to_string()
}

async fn run(
    profile: &ConnectionProfile,
    mode: TransactionMode,
    sql: &str,
    cancel: ScriptCancel,
) -> ScriptOutcome {
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    run_script(
        &DefaultQueryExecutor::new(),
        profile,
        ChunkReader::new(std::io::Cursor::new(sql.as_bytes().to_vec())),
        sql.len() as u64,
        &ScriptRunOptions {
            dialect: profile.database_type.family(),
            on_error: OnError::Stop,
            transaction: mode,
            coalesce_inserts: false,
            session_key: "run-file:live".into(),
            coalesce_max_rows: 500,
            coalesce_max_bytes: 1024 * 1024,
            definer: None,
        },
        tx,
        cancel,
        |_| Box::pin(async { ErrorDecision::Stop }),
    )
    .await
    .expect("the script is accepted")
}

async fn single(profile: &ConnectionProfile, sql: &str) -> ScriptOutcome {
    run(profile, TransactionMode::Single, sql, ScriptCancel::new()).await
}

async fn plain(profile: &ConnectionProfile, sql: &str) -> ScriptOutcome {
    run(profile, TransactionMode::None, sql, ScriptCancel::new()).await
}

async fn setup(profile: &ConnectionProfile, sql: &str) {
    let outcome = plain(profile, sql).await;
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
}

fn notices(outcome: &ScriptOutcome) -> String {
    let texts: Vec<_> = outcome.notices.iter().map(|n| n.fallback()).collect();
    texts.join("\n")
}

/// Run `sql` as one transaction and end its connection from outside while it
/// is in the statement `marker` finds.
async fn killed(profile: &ConnectionProfile, sql: &str, marker: &str) -> ScriptOutcome {
    let run = single(profile, sql);
    let kill = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        match profile.database_type {
            DatabaseType::Postgres => {
                rows(profile, &format!("SELECT pg_terminate_backend(pid)::text FROM pg_stat_activity WHERE query LIKE '%{marker}%' AND pid <> pg_backend_pid()")).await;
            }
            DatabaseType::MySql | DatabaseType::MariaDb => {
                let found = rows(profile, &format!("SELECT CAST(id AS CHAR) FROM information_schema.processlist WHERE info LIKE '%{marker}%' AND id <> CONNECTION_ID()")).await;
                setup(profile, &format!("KILL {}", found[0][0])).await;
            }
            DatabaseType::SqlServer => {
                let found = rows(profile, &format!("SELECT CAST(r.session_id AS varchar(9)) FROM sys.dm_exec_requests r CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t WHERE t.text LIKE '%{marker}%' AND r.session_id <> @@SPID")).await;
                setup(profile, &format!("KILL {}", found[0][0])).await;
            }
            _ => {
                let found = rows(profile, &format!("SELECT TO_CHAR(s.sid) || ',' || TO_CHAR(s.serial#) FROM v$session s JOIN v$sql q ON q.sql_id = s.sql_id WHERE q.sql_text LIKE '%{marker}%' AND s.sid <> SYS_CONTEXT('USERENV', 'SID')")).await;
                let kill = format!("ALTER SYSTEM KILL SESSION '{}' IMMEDIATE", found[0][0]);
                // ORA-00031: the session goes as soon as it can.
                for failure in plain(profile, &kill).await.failures {
                    assert!(failure.message.contains("ORA-00031"), "{}", failure.message);
                }
            }
        }
    };
    tokio::join!(run, kill).0
}

/// What holds on every engine: an error, a killed connection and a success.
async fn one_transaction(profile: &ConnectionProfile, table: &str, sleep: &str) {
    let db = profile.database_type;
    let go = if db == DatabaseType::SqlServer {
        "\nGO\n"
    } else {
        ";\n"
    };
    let insert = |n: i32| format!("INSERT INTO {table} VALUES ({n}){go}");

    let outcome = single(
        profile,
        &format!(
            "{}INSERT INTO runfile_nope VALUES (1){go}{}",
            insert(1),
            insert(2)
        ),
    )
    .await;
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack, "{db:?}");
    assert_eq!(count(profile, table).await, "0", "{db:?}");

    let sleep_unit = if db == DatabaseType::Oracle {
        format!("{sleep}\n/\n")
    } else {
        format!("{sleep}{go}")
    };
    let outcome = killed(
        profile,
        &format!("{}{sleep_unit}{}", insert(3), insert(4)),
        "runfile_marker",
    )
    .await;
    // A PL/SQL block could have committed before it was ended, and MySQL can
    // no longer say whether it could undo everything.
    let expected = match db {
        DatabaseType::Oracle | DatabaseType::MySql | DatabaseType::MariaDb => {
            ScriptTransaction::Unknown
        }
        _ => ScriptTransaction::RolledBack,
    };
    assert_eq!(
        outcome.transaction,
        expected,
        "{db:?} {}",
        notices(&outcome)
    );
    assert!(outcome.stopped_on_error);
    assert_eq!(count(profile, table).await, "0", "{db:?}");

    let outcome = single(profile, &format!("{}{}", insert(5), insert(6))).await;
    assert_eq!(outcome.transaction, ScriptTransaction::Committed, "{db:?}");
    assert_eq!(count(profile, table).await, "2", "{db:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres() {
    let Some(admin) = server(DatabaseType::Postgres) else {
        return;
    };
    setup(
        &admin,
        "DROP DATABASE IF EXISTS runfile_live_pg WITH (FORCE); CREATE DATABASE runfile_live_pg;",
    )
    .await;
    let mut profile = admin.clone();
    profile.database = Some("runfile_live_pg".into());
    setup(&profile, "CREATE TABLE t (a INT);").await;
    one_transaction(&profile, "t", "SELECT pg_sleep(20) /* runfile_marker */").await;
    setup(&admin, "DROP DATABASE runfile_live_pg WITH (FORCE);").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_server() {
    let Some(admin) = server(DatabaseType::SqlServer) else {
        return;
    };
    let drop = "IF DB_ID('runfile_live_ms') IS NOT NULL BEGIN ALTER DATABASE runfile_live_ms SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE runfile_live_ms; END\nGO\n";
    setup(&admin, &format!("{drop}CREATE DATABASE runfile_live_ms")).await;
    let mut profile = admin.clone();
    profile.database = Some("runfile_live_ms".into());
    setup(&profile, "CREATE TABLE t (a INT)").await;
    one_transaction(
        &profile,
        "t",
        "WAITFOR DELAY '00:00:20' /* runfile_marker */",
    )
    .await;
    let outcome = single(
        &profile,
        "INSERT INTO t VALUES (7)\nGO\nCOMMIT\nBEGIN TRAN\nGO\nINSERT INTO runfile_nope VALUES (1)\n",
    )
    .await;
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert_eq!(count(&profile, "t").await, "3");
    setup(&admin, drop).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn oracle() {
    let Some(profile) = server(DatabaseType::Oracle) else {
        return;
    };
    plain(&profile, "DROP TABLE runfile_live_t PURGE;").await;
    setup(&profile, "CREATE TABLE runfile_live_t (a NUMBER);").await;
    one_transaction(
        &profile,
        "runfile_live_t",
        "BEGIN /* runfile_marker */ DBMS_SESSION.SLEEP(20); END;",
    )
    .await;
    setup(&profile, "DROP TABLE runfile_live_t PURGE;").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql() {
    let Some(admin) = server(DatabaseType::MySql) else {
        return;
    };
    setup(
        &admin,
        "DROP DATABASE IF EXISTS runfile_live_my; CREATE DATABASE runfile_live_my;",
    )
    .await;
    let mut profile = admin.clone();
    profile.database = Some("runfile_live_my".into());
    setup(&profile, "CREATE TABLE t (a INT) ENGINE=InnoDB;").await;
    one_transaction(&profile, "t", "SELECT SLEEP(20) /* runfile_marker */").await;

    setup(&profile, "CREATE TABLE isam (a INT) ENGINE=MyISAM;").await;
    let outcome = single(
        &profile,
        "INSERT INTO isam VALUES (1);\nINSERT INTO nope VALUES (1);",
    )
    .await;
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(notices(&outcome).contains("could not undo everything"));

    let script = "INSERT INTO isam VALUES (2);\nSELECT SLEEP(20) /* runfile_marker */;";
    let outcome = killed(&profile, script, "runfile_marker").await;
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(
        notices(&outcome).contains("SHOW TABLE STATUS"),
        "{}",
        notices(&outcome)
    );

    let cancel = ScriptCancel::new();
    let stop = cancel.clone();
    let (outcome, ()) = tokio::join!(
        run(&profile, TransactionMode::Single, script, cancel),
        async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            stop.cancel();
        }
    );
    assert!(outcome.cancelled);
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert_eq!(count(&profile, "isam").await, "3");

    // With autocommit off, the last SELECT opens a transaction of its own.
    let outcome = plain(
        &profile,
        "SET autocommit=0;\nINSERT INTO t VALUES (9);\nCOMMIT;\nSELECT a FROM t;",
    )
    .await;
    assert!(!outcome.stopped_on_error, "{}", notices(&outcome));
    assert!(notices(&outcome).contains("a view or function"));
    let outcome = plain(&profile, "SET autocommit=0;\nINSERT INTO t VALUES (10);").await;
    assert!(outcome.stopped_on_error && notices(&outcome).contains("left a transaction open"));
    assert_eq!(rows(&profile, "SELECT a FROM t WHERE a > 8").await, [["9"]]);

    // Reading a view can write: once where a rollback undoes it, once where
    // it does not.
    setup(&profile, WRITING_VIEWS).await;
    let outcome = plain(&profile, "SET autocommit=0;\nSELECT x FROM into_t;").await;
    assert!(!outcome.stopped_on_error, "{}", notices(&outcome));
    assert!(notices(&outcome).contains("a view or function"));
    assert_eq!(rows(&profile, "SELECT a FROM t WHERE a > 8").await, [["9"]]);
    let script = "SELECT x FROM into_isam;\nSELECT SLEEP(20) /* runfile_marker */;";
    let outcome = killed(&profile, script, "runfile_marker").await;
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert_eq!(count(&profile, "isam").await, "4", "MyISAM kept the row");

    // The server rejects the first piece, and what follows it never runs.
    for script in [
        "--DELETE FROM isam; DELETE FROM isam;",
        "--x\nDELETE FROM isam WHERE a = 0; DELETE FROM isam;",
    ] {
        let outcome = plain(&profile, script).await;
        assert_eq!(
            (outcome.units_done, outcome.units_failed),
            (0, 1),
            "{script}"
        );
        assert!(outcome.stopped_on_error, "{script}");
        assert_eq!(count(&profile, "isam").await, "4", "{script}");
    }
    assert_eq!(
        plain(&profile, "SELECT 5--1; -- x\nSELECT 2;")
            .await
            .units_done,
        2
    );

    // DROP PREPARE commits nothing.
    let script = "INSERT INTO t VALUES (13);\nPREPARE p FROM 'SELECT 1';\nDROP PREPARE p;\nINSERT INTO nope VALUES (1);";
    let outcome = single(&profile, script).await;
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
    assert_eq!(rows(&profile, "SELECT a FROM t WHERE a > 8").await, [["9"]]);

    if admin.database_type == DatabaseType::MariaDb {
        let block = "SET autocommit=0;\nINSERT INTO t VALUES (11);\nDELIMITER //\nBEGIN NOT ATOMIC SELECT 1; END//\nDELIMITER ;\nSELECT 1;";
        let outcome = plain(&profile, block).await;
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert!(outcome.stopped_on_error && notices(&outcome).contains("left a transaction open"));
        assert_eq!(rows(&profile, "SELECT a FROM t WHERE a > 8").await, [["9"]]);
    }
    setup(&admin, "DROP DATABASE runfile_live_my;").await;
}

const WRITING_VIEWS: &str = "DELIMITER //
CREATE FUNCTION w_t() RETURNS INT DETERMINISTIC MODIFIES SQL DATA BEGIN INSERT INTO t VALUES (12); RETURN 1; END//
CREATE FUNCTION w_isam() RETURNS INT DETERMINISTIC MODIFIES SQL DATA BEGIN INSERT INTO isam VALUES (12); RETURN 1; END//
DELIMITER ;
CREATE VIEW into_t AS SELECT w_t() AS x;
CREATE VIEW into_isam AS SELECT w_isam() AS x;
";

const SOURCE: &str = r#"CREATE TABLE t (a INT, s VARCHAR(20));
CREATE TABLE lg (id INT AUTO_INCREMENT PRIMARY KEY, m VARCHAR(40));
CREATE TABLE runfile_live_other.ext (a INT);
CREATE TABLE runfile_live_other.t (a INT);
INSERT INTO t VALUES (1, 'x'), (2, 'y');
CREATE VIEW z_base AS SELECT a, s FROM t;
CREATE VIEW a_top AS SELECT z.a FROM z_base z JOIN runfile_live_other.ext e ON e.a = z.a;
SET sql_mode = 'PIPES_AS_CONCAT,ANSI_QUOTES';
DELIMITER //
CREATE FUNCTION pc(x VARCHAR(9)) RETURNS VARCHAR(20) DETERMINISTIC RETURN x || '!'//
CREATE PROCEDURE "p ansi"() BEGIN INSERT INTO "lg" (m) SELECT 'p;' || "s" FROM "t"; END//
DELIMITER ;
SET sql_mode = DEFAULT;
CREATE VIEW v_fn AS SELECT pc(s) AS x FROM t;
CREATE TRIGGER `runfile_live_src`.`t_BI` AFTER INSERT ON `runfile_live_src`.`t` FOR EACH ROW INSERT INTO lg (m) VALUES ('second');
CREATE TRIGGER z_first AFTER INSERT ON t FOR EACH ROW PRECEDES t_BI INSERT INTO lg (m) VALUES ('first');
CREATE TRIGGER a_last AFTER INSERT ON t FOR EACH ROW FOLLOWS t_BI INSERT INTO lg (m) VALUES ('third');
CREATE PROCEDURE hard() INSERT INTO runfile_live_src.lg (m) VALUES ('hard');
CREATE VIEW namesake AS SELECT runfile_live_src.t.a FROM t JOIN runfile_live_other.t ON runfile_live_src.t.a > runfile_live_other.t.a JOIN z_base zb ON zb.a = runfile_live_src.t.a;
CREATE EVENT ev ON SCHEDULE EVERY 1 YEAR DO SELECT 1;
"#;

// Not covered: generated columns, on any engine, and with them a versioned
// table that declares its ROW START and ROW END columns. The export writes
// their values into the INSERTs, and the server refuses those.
const MARIADB: &str = r#"CREATE TABLE sv (a INT) WITH SYSTEM VERSIONING;
INSERT INTO sv VALUES (1);
UPDATE sv SET a = 2;
SET sql_mode = 'ORACLE';
DELIMITER //
CREATE PACKAGE pk AS PROCEDURE p1; END//
CREATE PACKAGE BODY pk AS PROCEDURE p1 AS BEGIN SELECT 1; END; END//
DELIMITER ;
"#;

const SHAPE: [&str; 3] = [
    "SELECT trigger_name, CAST(action_order AS CHAR), REPLACE(sql_mode, 'NO_AUTO_CREATE_USER,', ''), action_statement FROM information_schema.triggers WHERE trigger_schema = DATABASE() ORDER BY 2, 1",
    "SELECT routine_name, REPLACE(sql_mode, 'NO_AUTO_CREATE_USER,', ''), collation_connection, routine_definition FROM information_schema.routines WHERE routine_schema = DATABASE() AND routine_type IN ('PROCEDURE', 'FUNCTION') ORDER BY 1",
    "SELECT table_name, REPLACE(view_definition, CONCAT('`', DATABASE(), '`.'), '') FROM information_schema.views WHERE table_schema = DATABASE() AND table_name <> 'namesake' ORDER BY 1",
];

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_dump_restores_under_another_name() {
    let Some(admin) = server(DatabaseType::MySql) else {
        return;
    };
    let drop = "DROP DATABASE IF EXISTS runfile_live_src; DROP DATABASE IF EXISTS runfile_live_dst; DROP DATABASE IF EXISTS runfile_live_other;";
    setup(&admin, &format!("{drop} CREATE DATABASE runfile_live_src; CREATE DATABASE runfile_live_dst; CREATE DATABASE runfile_live_other;")).await;
    let on = |name: &str| {
        let mut profile = admin.clone();
        profile.database = Some(name.into());
        profile
    };
    let (source, target) = (on("runfile_live_src"), on("runfile_live_dst"));
    setup(&source, SOURCE).await;
    let mariadb = admin.database_type == DatabaseType::MariaDb;
    if mariadb {
        setup(&source, MARIADB).await;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("dump.sql");
    let report = run_database_dump(
        &Services::new(),
        &source,
        "runfile_live_src",
        &path,
        &DumpOptions {
            drop_if_exists: true,
            ..DumpOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .expect("dumps");
    let path = report.saved_to.clone().expect("a file");
    let warnings: Vec<_> = report.warnings.iter().map(|w| w.fallback()).collect();
    assert_eq!(warnings.len(), 3 + usize::from(mariadb), "{warnings:?}");
    let left_out = if mariadb { ": ev, pk" } else { ": ev" };
    for expected in ["hard: its definition", "namesake: its definition", left_out] {
        assert!(
            warnings.iter().any(|w| w.contains(expected)),
            "{warnings:?}"
        );
    }

    let script = std::fs::read_to_string(&path).expect("dump");
    let history = "sv: the export has the current rows";
    assert_eq!(warnings.iter().any(|w| w.contains(history)), mariadb);
    assert_eq!(script.contains(history), mariadb);
    // Twice: the second run drops and replaces what the first created.
    for _ in 0..2 {
        let outcome = plain(&target, &script).await;
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(count(&target, "lg").await, "0", "no trigger fired");
    }
    for sql in SHAPE {
        assert_eq!(rows(&source, sql).await, rows(&target, sql).await, "{sql}");
    }

    setup(&target, "INSERT INTO t VALUES (3, 'z'); CALL `p ansi`(); INSERT INTO runfile_live_other.ext VALUES (3);").await;
    assert_eq!(
        rows(&target, "SELECT m FROM lg ORDER BY id").await.concat(),
        ["first", "second", "third", "p;x", "p;y", "p;z"]
    );
    assert_eq!(rows(&target, "SELECT a FROM a_top").await, [["3"]]);
    assert_eq!(
        rows(&target, "SELECT x FROM v_fn ORDER BY 1")
            .await
            .concat(),
        ["x!", "y!", "z!"]
    );
    assert!(
        rows(&source, "SELECT a FROM a_top").await.is_empty(),
        "the source has no 3"
    );
    // It still reads the source, as the warning says.
    assert!(rows(&target, "SELECT a FROM namesake").await.is_empty());
    if mariadb {
        assert_eq!(rows(&target, "SELECT a FROM sv").await, [["2"]]);
    }
    assert_eq!(count(&source, "lg").await, "0", "the source is untouched");
    assert_eq!(count(&source, "t").await, "2");

    // Under its own name, where nothing is left of the original: `namesake`
    // keeps its database and still has to come after the view it reads.
    let mut before = Vec::new();
    for sql in SHAPE {
        before.push(rows(&source, sql).await);
    }
    setup(
        &admin,
        "DROP DATABASE runfile_live_src; CREATE DATABASE runfile_live_src;",
    )
    .await;
    let outcome = plain(&source, &script).await;
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    for (sql, before) in SHAPE.into_iter().zip(before) {
        assert_eq!(rows(&source, sql).await, before, "{sql}");
    }
    setup(&admin, drop).await;
}
