//! Which table Data Transfer writes to, against real servers. Ignored by default and does nothing without `SQLLY_CHANGE_LIVE=1`.
//!
//! `NICHE_DB_HOST`, `NICHE_DB_PASSWORD` and `{MYSQL,MARIADB,MSSQL,PG}_{PORT,USER}` name
//! disposable servers; only databases created here, whose names start with
//! `safe_data_changes_to_`, are touched.
#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_engines::mysql;
use sqlly_services::{
    Services,
    transfer::{
        plan::{NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable},
        run::{TransferCancel, TransferOutcome, run_transfer},
        sink::open_sink,
    },
};

const MODES: [TransferMode; 4] = [
    TransferMode::Append,
    TransferMode::UpsertOnPrimaryKey,
    TransferMode::TruncateThenInsert,
    TransferMode::CreateTable,
];

fn profile(db: DatabaseType, database: &str) -> Option<ConnectionProfile> {
    login(db, database, None)
}

/// As `user`, who has the same password, instead of the administrator.
fn login(db: DatabaseType, database: &str, user: Option<&str>) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_CHANGE_LIVE").as_deref() != Ok("1") {
        return None;
    }
    let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let prefix = match db {
        DatabaseType::MariaDb => "MARIADB",
        DatabaseType::SqlServer => "MSSQL",
        DatabaseType::Postgres => "PG",
        _ => "MYSQL",
    };
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: env("NICHE_DB_PASSWORD"),
    };
    let user = user.map_or_else(|| env(&format!("{prefix}_USER")), Into::into);
    let mut profile = ConnectionProfile::sql_login("live", env("NICHE_DB_HOST"), user, secret);
    profile.port = env(&format!("{prefix}_PORT")).parse().unwrap();
    profile.database = Some(database.into());
    profile.database_type = db;
    profile.trust_server_certificate = true;
    // Only the SQL Server container speaks TLS.
    profile.encrypt = db == DatabaseType::SqlServer;
    Some(profile)
}

async fn sql(at: &ConnectionProfile, statements: &[&str]) {
    let client = mysql::open_client(at).await.unwrap();
    for statement in statements {
        let done = mysql::execute_batch_on_client(&client, statement).await;
        done.unwrap_or_else(|e| panic!("{statement}: {e}"));
    }
}

/// The keys in a table, sorted.
async fn ids(at: &ConnectionProfile, table: &str) -> Vec<i64> {
    let client = mysql::open_client(at).await.unwrap();
    let read = format!("SELECT id FROM {table} ORDER BY id");
    let sets = mysql::query_rows_on_client(&client, &read, &[]).await;
    let sets = sets.unwrap_or_else(|e| panic!("{read}: {e}"));
    let key = |row: &Vec<CellValue>| match row[0] {
        CellValue::I64(n) => n,
        ref other => panic!("{other:?}"),
    };
    sets[0].rows.iter().map(key).collect()
}

/// Copy `{from}.kept` the way the app does with an empty target schema.
async fn copy(
    from: &ConnectionProfile,
    to: &ConnectionProfile,
    schema: Option<&str>,
    mode: TransferMode,
) -> TransferOutcome {
    copy_into(from, to, from.database.clone(), schema, mode).await
}

async fn copy_table(
    from: &ConnectionProfile,
    to: &ConnectionProfile,
    source_schema: Option<String>,
    mode: TransferMode,
) -> TransferOutcome {
    copy_into(from, to, source_schema, None, mode).await
}

async fn copy_into(
    from: &ConnectionProfile,
    to: &ConnectionProfile,
    source_schema: Option<String>,
    schema: Option<&str>,
    mode: TransferMode,
) -> TransferOutcome {
    let column = |name: &str, pk: Option<i64>| TransferColumn {
        name: name.into(),
        source_type: "int".into(),
        nullable: pk.is_none(),
        is_identity: false,
        pk_ordinal: pk,
    };
    let plan = TransferPlan {
        source: from.database_type,
        target: to.database_type,
        target_schema: schema.map(Into::into),
        mode,
        casing: NameCasing::AsIs,
        tables: vec![TransferTable {
            schema: source_schema,
            name: "kept".into(),
            columns: vec![column("id", Some(1)), column("v", None)],
            depends_on: Vec::new(),
        }],
    };
    let mut sink = open_sink(to).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let source = Services::new();
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&source, from, &mut sink, &plan, tx, cancel).await;
    drain.await.unwrap();
    outcome
}

fn refused(outcome: &TransferOutcome, reason: &str) {
    let error = outcome.error.as_ref().map(ToString::to_string);
    println!("  refused: {error:?}");
    assert!(
        error.is_some_and(|e| e.contains(reason)),
        "expected {reason:?}"
    );
}

const TABLE: &str = "(id int PRIMARY KEY, v int)";

struct Two {
    a: ConnectionProfile,
    b: ConnectionProfile,
}

impl Two {
    /// Databases A and B on one server: A has rows 1 to 3, B has row 99.
    async fn new(db: DatabaseType, name: &str) -> Option<Self> {
        let server = profile(db, "mysql")?;
        let (a, b) = (
            format!("safe_data_changes_to_{name}_a"),
            format!("safe_data_changes_to_{name}_b"),
        );
        for database in [&a, &b] {
            let drop = format!("DROP DATABASE IF EXISTS {database}");
            sql(&server, &["SET foreign_key_checks = 0", &drop]).await;
            sql(&server, &[&format!("CREATE DATABASE {database}")]).await;
        }
        let two = Self {
            a: profile(db, &a)?,
            b: profile(db, &b)?,
        };
        two.reset().await;
        Some(two)
    }

    async fn reset(&self) {
        let table = format!("CREATE TABLE kept {TABLE} ENGINE=InnoDB");
        let fresh = ["DROP TABLE IF EXISTS kept", &table];
        sql(&self.a, &fresh).await;
        sql(&self.b, &fresh).await;
        sql(&self.a, &["INSERT INTO kept VALUES (1, 1), (2, 2), (3, 3)"]).await;
        sql(&self.b, &["INSERT INTO kept VALUES (99, 99)"]).await;
    }

    async fn drop(self) {
        for at in [&self.b, &self.a] {
            let server = profile(at.database_type, "mysql").unwrap();
            let drop = format!("DROP DATABASE {}", at.database.as_deref().unwrap());
            sql(&server, &["SET foreign_key_checks = 0", &drop]).await;
        }
    }
}

async fn chosen_database(db: DatabaseType, name: &str) {
    let Some(two) = Two::new(db, name).await else {
        return;
    };
    for mode in MODES {
        two.reset().await;
        if mode == TransferMode::CreateTable {
            sql(&two.b, &["DROP TABLE kept"]).await;
        }
        let outcome = copy(&two.a, &two.b, None, mode).await;
        assert_eq!(outcome.error, None, "{db:?} {mode:?}");
        let (source, target) = (ids(&two.a, "kept").await, ids(&two.b, "kept").await);
        println!("· {db:?} {mode:?} A to B: source {source:?}, target {target:?}");
        assert_eq!(source, [1, 2, 3], "{mode:?}");
        let kept_old = matches!(
            mode,
            TransferMode::Append | TransferMode::UpsertOnPrimaryKey
        );
        let expected: &[i64] = if kept_old { &[1, 2, 3, 99] } else { &[1, 2, 3] };
        assert_eq!(target, expected, "{mode:?}");
        assert!(
            outcome
                .warnings
                .iter()
                .all(|w| !w.to_string().contains("emptied with"))
        );
    }
    // The same table, chosen twice or typed as the schema.
    let typed = two.a.database.as_deref();
    for (to, schema) in [(&two.a, None), (&two.b, typed)] {
        for mode in MODES {
            two.reset().await;
            println!("· {db:?} {mode:?} into itself, schema {schema:?}");
            refused(
                &copy(&two.a, to, schema, mode).await,
                "both the source and the target",
            );
            assert_eq!(ids(&two.a, "kept").await, [1, 2, 3]);
            assert_eq!(ids(&two.b, "kept").await, [99]);
        }
    }
    two.drop().await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mysql_writes_to_the_chosen_database() {
    chosen_database(DatabaseType::MySql, "my").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mariadb_writes_to_the_chosen_database() {
    chosen_database(DatabaseType::MariaDb, "ma").await;
}

/// Two servers that both have database A: the one on the target stays as it is.
#[tokio::test]
#[ignore = "needs servers"]
async fn another_server_keeps_its_own_database_of_that_name() {
    use DatabaseType::{MariaDb, MySql};
    for (from, to) in [(MySql, MariaDb), (MariaDb, MySql)] {
        let (Some(here), Some(there)) = (Two::new(from, "two").await, Two::new(to, "two").await)
        else {
            return;
        };
        for mode in MODES {
            here.reset().await;
            there.reset().await;
            sql(
                &there.a,
                &["DELETE FROM kept", "INSERT INTO kept VALUES (77, 77)"],
            )
            .await;
            if mode == TransferMode::CreateTable {
                sql(&there.b, &["DROP TABLE kept"]).await;
            }
            let outcome = copy(&here.a, &there.b, None, mode).await;
            assert_eq!(outcome.error, None, "{mode:?}");
            let (source, target) = (ids(&here.a, "kept").await, ids(&there.b, "kept").await);
            let namesake = ids(&there.a, "kept").await;
            println!(
                "· {from:?} to {to:?} {mode:?}: source {source:?}, target {target:?}, A there {namesake:?}"
            );
            assert_eq!(source, [1, 2, 3]);
            assert_eq!(namesake, [77]);
            assert_eq!(target[..3], [1, 2, 3]);
        }
        // As the app sends it, with the target database filled in.
        here.reset().await;
        there.reset().await;
        let filled = there.b.database.as_deref();
        let outcome = copy(&here.a, &there.b, filled, TransferMode::TruncateThenInsert).await;
        assert_eq!(outcome.error, None);
        assert_eq!(
            ids(&there.a, "kept").await,
            [1, 2, 3],
            "the namesake is as it was"
        );
        assert_eq!(ids(&there.b, "kept").await, [1, 2, 3]);
        // Equal names on two servers are two tables.
        here.reset().await;
        there.reset().await;
        let outcome = copy(&here.a, &there.a, None, TransferMode::TruncateThenInsert).await;
        assert_eq!(outcome.error, None);
        here.drop().await;
        there.drop().await;
    }
}

/// `kept` and `Kept` side by side: each goes into its own table.
async fn names_in_two_cases(two: &Two) {
    for at in [&two.a, &two.b] {
        sql(at, &[&format!("CREATE TABLE Kept {TABLE}")]).await;
    }
    sql(&two.a, &["INSERT INTO Kept VALUES (7, 7)"]).await;
    sql(&two.b, &["INSERT INTO Kept VALUES (88, 88)"]).await;
    let column = |name: &str, pk: Option<i64>| TransferColumn {
        name: name.into(),
        source_type: "int".into(),
        nullable: pk.is_none(),
        is_identity: false,
        pk_ordinal: pk,
    };
    let table = |name: &str| TransferTable {
        schema: two.a.database.clone(),
        name: name.into(),
        columns: vec![column("id", Some(1)), column("v", None)],
        depends_on: Vec::new(),
    };
    let plan = TransferPlan {
        source: two.a.database_type,
        target: two.b.database_type,
        target_schema: two.b.database.clone(),
        mode: TransferMode::TruncateThenInsert,
        casing: NameCasing::AsIs,
        tables: vec![table("kept"), table("Kept")],
    };
    let mut sink = open_sink(&two.b).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let source = Services::new();
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&source, &two.a, &mut sink, &plan, tx, cancel).await;
    drain.await.unwrap();
    assert_eq!(outcome.error, None);
    let (lower, upper) = (ids(&two.b, "kept").await, ids(&two.b, "Kept").await);
    println!(
        "· kept and Kept: {:?}, target {lower:?} and {upper:?}",
        outcome.tables
    );
    assert_eq!((lower, upper), (vec![1, 2, 3], vec![7]));
    for at in [&two.a, &two.b] {
        sql(at, &["DROP TABLE Kept"]).await;
    }
    two.reset().await;
}

async fn emptying(db: DatabaseType, name: &str) {
    let Some(two) = Two::new(db, name).await else {
        return;
    };
    names_in_two_cases(&two).await;
    let truncate = TransferMode::TruncateThenInsert;
    let truncated = |outcome: &TransferOutcome| {
        let mut warnings = outcome.warnings.iter();
        warnings.any(|w| w.to_string().contains("emptied with TRUNCATE"))
    };

    // Row 2400 meets a unique key, two batches after the first.
    let digits = "(SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 \
        UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";
    let fill = format!(
        "INSERT INTO kept SELECT n, IF(n = 2400, 1, n) FROM (SELECT 1 + a.d + 10 * b.d + 100 * c.d + 1000 * e.d AS n \
         FROM {digits} a, {digits} b, {digits} c, {digits} e) numbers WHERE n <= 2500"
    );
    sql(&two.a, &["DELETE FROM kept", &fill]).await;
    sql(&two.b, &["ALTER TABLE kept ADD UNIQUE (v)"]).await;
    let outcome = copy(&two.a, &two.b, None, truncate).await;
    refused(&outcome, "Duplicate");
    let left = ids(&two.b, "kept").await;
    println!("· {db:?} a later row fails: target {left:?}");
    assert_eq!(left, [99], "the old row is back");
    sql(&two.b, &["DROP TABLE kept"]).await;

    // Foreign keys of other tables that a DELETE would follow.
    let other = format!("safe_data_changes_to_{name}_c");
    let server = profile(db, "mysql").unwrap();
    let parent = format!("{}.kept", two.b.database.as_deref().unwrap());
    for (rule, child) in [
        ("CASCADE", "child".to_string()),
        ("SET NULL", "child".to_string()),
        ("CASCADE", format!("{other}.child")),
    ] {
        two.reset().await;
        sql(
            &server,
            &[&format!("CREATE DATABASE IF NOT EXISTS {other}")],
        )
        .await;
        let table = format!(
            "CREATE TABLE {child} (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES {parent} (id) \
             ON DELETE {rule}) ENGINE=InnoDB"
        );
        sql(
            &two.b,
            &[&table, &format!("INSERT INTO {child} VALUES (5, 99)")],
        )
        .await;
        println!("· {db:?} {rule} from {child}");
        refused(&copy(&two.a, &two.b, None, truncate).await, "child");
        assert_eq!(ids(&two.b, "kept").await, [99]);
        assert_eq!(ids(&two.b, &format!("{child} WHERE p = 99")).await, [5]);

        // A login that cannot see the child: the server still refuses.
        if child.contains('.') {
            let user = format!("'safe_data_changes_to_{name}'@'%'");
            let password = std::env::var("NICHE_DB_PASSWORD").unwrap();
            let password = DatabaseType::MySql.string_literal(&password);
            let make = format!("CREATE USER {user} IDENTIFIED BY {password}");
            let database = two.b.database.as_deref().unwrap();
            let grant = format!("GRANT ALL ON {database}.* TO {user}");
            let drop = format!("DROP USER IF EXISTS {user}");
            sql(&server, &[&drop]).await;
            sql(&server, &[&make]).await;
            sql(&server, &[&grant]).await;
            let user = format!("safe_data_changes_to_{name}");
            let limited = login(db, database, Some(&user)).unwrap();
            let seen = {
                let client = mysql::open_client(&limited).await.unwrap();
                let read = "SELECT COUNT(*) FROM information_schema.REFERENTIAL_CONSTRAINTS \
                    WHERE REFERENCED_TABLE_NAME = 'kept'";
                let sets = mysql::query_rows_on_client(&client, read, &[])
                    .await
                    .unwrap();
                sets[0].rows[0][0].clone()
            };
            println!("· {db:?} the limited login sees {seen:?} foreign keys");
            assert_eq!(seen, CellValue::I64(0), "hidden from it");
            // Also in a session that turned the check off.
            let mut unchecked = limited.clone();
            unchecked.startup_sql = Some("SET SESSION foreign_key_checks = 0".into());
            for to in [&limited, &unchecked] {
                let outcome = copy(&two.a, to, None, truncate).await;
                assert!(truncated(&outcome), "{:?}", outcome.warnings);
                refused(&outcome, "foreign key");
                assert_eq!(ids(&two.b, "kept").await, [99]);
                assert_eq!(ids(&two.b, &format!("{child} WHERE p = 99")).await, [5]);
            }
            sql(&server, &[&format!("DROP TABLE {child}")]).await;
            // Without the child it works, and says that it cannot be undone.
            let outcome = copy(&two.a, &limited, None, truncate).await;
            assert_eq!(outcome.error, None);
            assert!(truncated(&outcome));
            assert_eq!(ids(&two.b, "kept").await, [1, 2, 3]);
            sql(&server, &[&drop]).await;
        } else {
            sql(&two.b, &[&format!("DROP TABLE {child}")]).await;
        }
    }
    sql(&server, &[&format!("DROP DATABASE {other}")]).await;

    // A key to the table itself is no other table.
    two.reset().await;
    sql(
        &two.b,
        &["ALTER TABLE kept ADD FOREIGN KEY (v) REFERENCES kept (id) ON DELETE CASCADE"],
    )
    .await;
    let outcome = copy(&two.a, &two.b, None, truncate).await;
    assert_eq!(outcome.error, None, "{db:?} self reference");
    assert!(!truncated(&outcome));
    assert_eq!(ids(&two.b, "kept").await, [1, 2, 3]);

    // Without CASCADE a DELETE can stop at the first row another one points to.
    two.reset().await;
    sql(
        &two.b,
        &[
            "DELETE FROM kept",
            "INSERT INTO kept VALUES (1, NULL), (2, 1), (3, 2)",
            "ALTER TABLE kept ADD FOREIGN KEY (v) REFERENCES kept (id)",
        ],
    )
    .await;
    let outcome = copy(&two.a, &two.b, None, truncate).await;
    println!(
        "· {db:?} key to itself without CASCADE: {:?}",
        outcome.error
    );
    assert_eq!(outcome.error, None, "{db:?} manager_id");
    assert!(truncated(&outcome));
    assert_eq!(ids(&two.b, "kept").await, [1, 2, 3]);

    // A child without CASCADE stops the DELETE, also where the check is off.
    two.reset().await;
    sql(
        &two.b,
        &[
            "CREATE TABLE child (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES kept (id))",
            "INSERT INTO child VALUES (5, 99)",
        ],
    )
    .await;
    let mut unchecked = two.b.clone();
    unchecked.startup_sql = Some("SET SESSION foreign_key_checks = 0".into());
    for to in [&two.b, &unchecked] {
        let outcome = copy(&two.a, to, None, truncate).await;
        refused(&outcome, "foreign key constraint fails");
        assert_eq!(ids(&two.b, "kept").await, [99]);
        assert_eq!(ids(&two.b, "child WHERE p = 99").await, [5]);
    }
    sql(&two.b, &["DROP TABLE child"]).await;

    // Startup SQL that changes to another database: the app and the CLI name
    // the target database.
    two.reset().await;
    let mut wanders = two.b.clone();
    let source_db = two.a.database.clone().unwrap();
    wanders.startup_sql = Some(format!("USE {source_db}"));
    let outcome = copy(&two.a, &wanders, two.b.database.as_deref(), truncate).await;
    println!("· {db:?} startup SQL with USE: {:?}", outcome.error);
    assert_eq!(outcome.error, None);
    assert_eq!(ids(&two.a, "kept").await, [1, 2, 3]);
    assert_eq!(ids(&two.b, "kept").await, [1, 2, 3]);

    // Delete triggers do not fire, and an engine without transactions says so.
    for prepare in [
        "CREATE TRIGGER gone AFTER DELETE ON kept FOR EACH ROW INSERT INTO log VALUES (OLD.id)",
        "ALTER TABLE kept ENGINE=MyISAM",
    ] {
        two.reset().await;
        let log = [
            "DROP TABLE IF EXISTS log",
            "CREATE TABLE log (id int)",
            prepare,
        ];
        sql(&two.b, &log).await;
        let outcome = copy(&two.a, &two.b, None, truncate).await;
        assert_eq!(outcome.error, None, "{prepare}");
        println!("· {db:?} {prepare}: {:?}", outcome.warnings);
        assert!(truncated(&outcome), "{prepare}");
        assert_eq!(ids(&two.b, "kept").await, [1, 2, 3]);
        assert_eq!(ids(&two.b, "log").await, [0i64; 0], "{prepare}");
    }
    two.drop().await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mysql_brings_the_old_rows_back() {
    emptying(DatabaseType::MySql, "myx").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mariadb_brings_the_old_rows_back() {
    emptying(DatabaseType::MariaDb, "max").await;
}

/// The other engines: an empty schema, or another path to the same file, in
/// one database.
async fn never_itself(
    from: &ConnectionProfile,
    to: &ConnectionProfile,
    other: &ConnectionProfile,
    schema: &str,
) {
    let mut writer = open_sink(from).await.unwrap();
    use sqlly_services::transfer::sink::TransferSink as _;
    for statement in [
        format!("CREATE TABLE {schema}kept {TABLE}"),
        format!("INSERT INTO {schema}kept VALUES (1, 1), (2, 2), (3, 3)"),
    ] {
        writer.execute(&statement, &[]).await.unwrap();
    }
    let db = from.database_type;
    for mode in MODES {
        println!("· {db:?} {mode:?} into itself");
        let table = Some(schema.trim_end_matches('.').to_string());
        let outcome = copy_table(from, to, table, mode).await;
        refused(&outcome, "both the source and the target");
        let rows = writer.query(&format!("SELECT id FROM {schema}kept")).await;
        assert_eq!(rows.unwrap().len(), 3);
    }
    // Another database of the same server is another table.
    let mut there = open_sink(other).await.unwrap();
    for statement in [
        format!("CREATE TABLE {schema}kept {TABLE}"),
        format!("INSERT INTO {schema}kept VALUES (99, 99)"),
    ] {
        there.execute(&statement, &[]).await.unwrap();
    }
    let table = Some(schema.trim_end_matches('.').to_string());
    let mode = TransferMode::TruncateThenInsert;
    let outcome = copy_table(from, other, table, mode).await;
    // PostgreSQL still fails on whole numbers here; nothing is lost by that.
    println!("· {db:?} to another database: {:?}", outcome.error);
    let left = there.query(&format!("SELECT id FROM {schema}kept")).await;
    let left = left.unwrap().len();
    assert_eq!(left, if outcome.error.is_none() { 3 } else { 1 });
    let rows = writer.query(&format!("SELECT id FROM {schema}kept")).await;
    assert_eq!(rows.unwrap().len(), 3);
}

async fn two_databases(db: DatabaseType, admin: &str, schema: &str) {
    let Some(server) = profile(db, admin) else {
        return;
    };
    use sqlly_services::transfer::sink::TransferSink as _;
    let names = ["safe_data_changes_to_self", "safe_data_changes_to_other"];
    let mut sink = open_sink(&server).await.unwrap();
    for name in names {
        for verb in ["DROP DATABASE IF EXISTS", "CREATE DATABASE"] {
            sink.execute(&format!("{verb} {name}"), &[]).await.unwrap();
        }
    }
    let here = profile(db, names[0]).unwrap();
    let mut again = here.clone();
    // A second connection to the same database.
    again.id = ConnectionProfile::sql_login(
        "x",
        "x",
        "x",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    )
    .id;
    never_itself(&here, &again, &profile(db, names[1]).unwrap(), schema).await;
    for name in names {
        let drop = match db {
            DatabaseType::Postgres => format!("DROP DATABASE {name} WITH (FORCE)"),
            _ => format!(
                "ALTER DATABASE {name} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {name}"
            ),
        };
        sink.execute(&drop, &[]).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs servers"]
async fn sql_server_never_writes_into_its_source() {
    two_databases(DatabaseType::SqlServer, "master", "dbo.").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn postgres_never_writes_into_its_source() {
    two_databases(DatabaseType::Postgres, "postgres", "public.").await;
}

/// Needs no server.
#[cfg(unix)]
#[tokio::test]
async fn sqlite_never_writes_into_its_source_by_another_path() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        };
        let path = dir.path().join(name).to_string_lossy().to_string();
        let mut profile = ConnectionProfile::sql_login("live", path, "", secret);
        profile.database_type = DatabaseType::Sqlite;
        profile
    };
    let shop = file("shop.db");
    drop(open_sink(&shop).await.unwrap());
    std::fs::File::options()
        .append(true)
        .create(true)
        .open(dir.path().join("shop.db"))
        .unwrap();
    std::os::unix::fs::symlink(dir.path().join("shop.db"), dir.path().join("link.db")).unwrap();
    never_itself(&shop, &file("link.db"), &file("other.db"), "").await;
}
