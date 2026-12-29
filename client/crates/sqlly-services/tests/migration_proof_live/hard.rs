//! Data that differs, or was never read, in ways a server hides. Whatever the
//! check says about these, it must not be that they match.

use sqlly_services::datacompare::proof::report::NotRun;
use sqlly_services::datacompare::proof::run::Progress;
use sqlly_services::query::TransactionEnd;

use super::*;

const TWO: &str = "migration_proof_two";

fn find(dialect: Dialect) -> Option<Server> {
    let found = servers().into_iter().find(|s| s.side.dialect == dialect);
    if found.is_none() {
        eprintln!("skipping: {dialect:?} is not set");
    }
    found
}

fn queries(server: &Server) -> Arc<dyn sqlly_services::query::QueryExecutor> {
    server.side.queries.clone()
}

/// The same server, another database, and optionally another login.
fn on(server: &Server, database: &str, login: Option<(&str, &str)>) -> Server {
    let mut profile = (*server.side.profile).clone();
    profile.id = ConnectionProfile::sql_login("x", "x", "x", secret("x")).id;
    profile.name = format!("{database} {}", login.map_or("admin", |l| l.0));
    profile.database = Some(database.into());
    if let Some((user, password)) = login {
        profile.authentication =
            ConnectionProfile::sql_login("x", "x", user, secret(password)).authentication;
    }
    Server {
        side: Side::new(profile, queries(server), MaskingRules::default()).unwrap(),
        schemas: Vec::new(),
    }
}

fn secret(password: &str) -> SecretRef {
    SecretRef {
        provider: SecretProvider::InMemory,
        key: password.into(),
    }
}

/// An empty second database beside the first.
async fn second(server: &Server) -> Server {
    drop_second(server).await;
    server.exec(&format!("CREATE DATABASE {TWO}")).await;
    on(server, TWO, None)
}

async fn drop_second(server: &Server) {
    server
        .side
        .queries
        .evict_profile(&on(server, TWO, None).side.profile);
    let sql = match server.side.dialect {
        Dialect::SqlServer => format!(
            "IF DB_ID('{TWO}') IS NOT NULL BEGIN ALTER DATABASE {TWO} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {TWO}; END"
        ),
        Dialect::Postgres => format!("DROP DATABASE IF EXISTS {TWO} WITH (FORCE)"),
        _ => format!("DROP DATABASE IF EXISTS {TWO}"),
    };
    server.exec(&sql).await;
}

async fn both(a: &Server, b: &Server, sql: &str) {
    a.exec(sql).await;
    b.exec(sql).await;
}

async fn plan_of(source: &Server, target: &Server, prefix: &str) -> Plan {
    let mut plan = draft_plan(
        (&source.side, source.endpoint()),
        (&target.side, target.endpoint()),
        &CancellationToken::new(),
    )
    .await
    .expect("read both catalogs");
    plan.tables
        .retain(|p| p.source.table.to_lowercase().starts_with(prefix));
    assert_eq!(plan.tables.len(), 1, "{plan:#?}");
    plan
}

async fn go(plan: &Plan, a: &Server, b: &Server, c: (Checkpoint, Earlier)) -> Option<Report> {
    run(
        plan.clone(),
        a.side.clone(),
        b.side.clone(),
        c.0,
        c.1,
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await
    .ok()
}

fn verdict(report: &Report) -> Verdict {
    planned(report).next().expect("the table").verdict
}

/// Collects every false match, so that one run shows all of them.
#[derive(Default)]
struct Wrong(Vec<String>);

impl Wrong {
    fn no_match(&mut self, what: &str, report: Option<&Report>) {
        let got = report.map(verdict);
        println!("{what}: {got:?}");
        if got == Some(Verdict::Matched) {
            self.0.push(what.into());
        }
    }

    fn is_match(&mut self, what: &str, report: Option<&Report>) {
        let got = report.map(verdict);
        println!("{what}: {got:?}");
        if got != Some(Verdict::Matched) {
            self.0.push(format!("{what} should match: {report:#?}"));
        }
    }

    fn done(self) {
        assert!(self.0.is_empty(), "WRONG: {:#?}", self.0);
    }
}

async fn one(a: &Server, b: &Server) -> Option<Report> {
    let plan = plan_of(a, b, "mp_hard").await;
    go(&plan, a, b, (Checkpoint::none(), Earlier::default())).await
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_server_values_whose_text_hides_a_difference() {
    let Some(a) = find(Dialect::SqlServer) else {
        return;
    };
    let b = second(&a).await;
    let mut wrong = Wrong::default();
    for (ty, left, right, ranges) in [
        (
            "sql_variant",
            "CONVERT(float, 0.12345678)",
            "CONVERT(float, 0.12345679)",
            9,
        ),
        (
            "sql_variant",
            "CONVERT(real, 16777216)",
            "CONVERT(real, 16777218)",
            9,
        ),
        (
            "sql_variant",
            "CONVERT(datetime, '2024-01-01T10:00:01')",
            "CONVERT(datetime, '2024-01-01T10:00:02')",
            9,
        ),
        (
            "sql_variant",
            "CONVERT(money, 1.2345)",
            "CONVERT(money, 1.2346)",
            9,
        ),
        ("sql_variant", "CONVERT(int, 1)", "CONVERT(bigint, 1)", 9),
        (
            "sql_variant",
            "CONVERT(int, 1)",
            "CONVERT(varchar(5), '1')",
            9,
        ),
        (
            "sql_variant",
            "CONVERT(decimal(9,2), 1)",
            "CONVERT(decimal(9,3), 1)",
            9,
        ),
        (
            "sql_variant",
            "CONVERT(varbinary(4), 0x01)",
            "CONVERT(varbinary(4), 0x0100)",
            9,
        ),
        (
            "geometry",
            "geometry::Point(1, 2, 0)",
            "geometry::Point(1, 2, 4326)",
            9,
        ),
        (
            "geography",
            "geography::Point(1, 2, 4326)",
            "geography::Point(1, 2, 4258)",
            9,
        ),
        // Broken halves of a character pair, against what a careless
        // conversion turns them into; read as rows and as checksums.
        ("nvarchar(10)", "NCHAR(55357)", "NCHAR(65533)", 9),
        ("nvarchar(10)", "NCHAR(55357)", "NCHAR(65533)", 1),
        ("nvarchar(10)", "NCHAR(55357)", "NCHAR(55358)", 1),
    ] {
        for (server, value) in [(&a, left), (&b, right)] {
            let _ = server.try_exec("DROP TABLE mp_hard").await;
            server
                .exec(&format!(
                    // One row at a time: rows of one VALUES list are first
                    // turned into one type.
                    "CREATE TABLE mp_hard (id int PRIMARY KEY, v {ty}); INSERT INTO mp_hard VALUES (1, {}); INSERT INTO mp_hard VALUES (2, {}); INSERT INTO mp_hard VALUES (3, {value})",
                    if ty == "nvarchar(10)" { "N'a'" } else { left },
                    if ty == "nvarchar(10)" { "N'b'" } else { left },
                ))
                .await;
        }
        let mut plan = plan_of(&a, &b, "mp_hard").await;
        plan.limits.rows_per_range = ranges;
        let report = go(&plan, &a, &b, (Checkpoint::none(), Earlier::default())).await;
        wrong.no_match(
            &format!("{ty} {left} / {right} by {ranges}"),
            report.as_ref(),
        );
    }
    // The same values still match.
    for value in [
        "CONVERT(float, 0.12345678)",
        "CONVERT(datetime, '2024-01-01T10:00:01.123')",
        "CONVERT(money, 1.2345)",
        "CONVERT(nvarchar(9), N'é')",
        "CONVERT(uniqueidentifier, '6f9619ff-8b86-d011-b42d-00c04fc964ff')",
        "CONVERT(varbinary(4), 0x01FF)",
        "CONVERT(date, '2024-01-01')",
        "CONVERT(datetimeoffset(3), '2024-01-01T10:00:01.123+02:00')",
        "CONVERT(time(7), '10:00:01.1234567')",
        "CONVERT(bit, 1)",
        "CONVERT(decimal(20,5), 1.5)",
    ] {
        for server in [&a, &b] {
            let _ = server.try_exec("DROP TABLE mp_hard").await;
            server
                .exec(&format!(
                    "CREATE TABLE mp_hard (id int PRIMARY KEY, v sql_variant, g geography); INSERT INTO mp_hard VALUES (1, {value}, geography::Point(1, 2, 4326))"
                ))
                .await;
        }
        wrong.is_match(
            &format!("same sql_variant {value}"),
            one(&a, &b).await.as_ref(),
        );
    }
    a.exec("DROP TABLE mp_hard").await;
    drop_second(&a).await;
    wrong.done();
}

/// `setup` runs on both sides and must match; `sneak` then changes the target
/// without changing its number of rows. A resumed run has to see it.
async fn sneaked(
    wrong: &mut Wrong,
    what: &str,
    (a, b): (&Server, &Server),
    setup: &str,
    sneak: &[&str],
) {
    for server in [a, b] {
        for table in ["mp_hard", "mp_stage", "mp_out"] {
            let _ = server.try_exec(&format!("DROP TABLE {table}")).await;
        }
        for sql in setup.split(";;").filter(|s| !s.trim().is_empty()) {
            server.exec(sql).await;
        }
    }
    // Marks of tables made in this very second are not relied on.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    let plan = plan_of(a, b, "mp_hard").await;
    let header = Header::new(plan.fingerprint(), "a".into(), "b".into());
    let open = |how| Checkpoint::open(&path, &header, "t", how).unwrap();
    let first = go(&plan, a, b, open(Existing::Refuse)).await;
    wrong.is_match(&format!("{what}, before"), first.as_ref());
    for sql in sneak {
        b.exec(sql).await;
    }
    let after = go(&plan, a, b, open(Existing::Resume)).await;
    wrong.no_match(what, after.as_ref());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_replaced_between_two_runs_is_read_again() {
    let mut wrong = Wrong::default();
    if let Some(a) = find(Dialect::SqlServer) {
        let b = second(&a).await;
        let make = "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20));; INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')";
        sneaked(
            &mut wrong,
            "SQL Server drop and recreate",
            (&a, &b),
            make,
            &[
                "DROP TABLE mp_hard",
                "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))",
                "INSERT INTO mp_hard VALUES (1, 'a'), (2, 'CHANGED')",
            ],
        )
        .await;
        let _ = a.try_exec("DROP PARTITION SCHEME mp_ps").await;
        let _ = a.try_exec("DROP PARTITION FUNCTION mp_pf").await;
        sneaked(&mut wrong, "SQL Server partition switch", (&a, &b), "CREATE PARTITION FUNCTION mp_pf (int) AS RANGE LEFT FOR VALUES (1);; CREATE PARTITION SCHEME mp_ps AS PARTITION mp_pf ALL TO ([PRIMARY]);; CREATE TABLE mp_hard (id int NOT NULL PRIMARY KEY, note varchar(20)) ON mp_ps(id);; CREATE TABLE mp_stage (id int NOT NULL PRIMARY KEY CHECK (id > 1), note varchar(20)) ON [PRIMARY];; CREATE TABLE mp_out (id int NOT NULL PRIMARY KEY, note varchar(20)) ON [PRIMARY];; INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b');; INSERT INTO mp_stage VALUES (2, 'CHANGED')", &[
            "ALTER TABLE mp_hard SWITCH PARTITION 2 TO mp_out",
            "ALTER TABLE mp_stage SWITCH TO mp_hard PARTITION 2",
        ])
        .await;
        for table in ["mp_hard", "mp_stage", "mp_out"] {
            let _ = a.try_exec(&format!("DROP TABLE {table}")).await;
        }
        let _ = a.try_exec("DROP PARTITION SCHEME mp_ps").await;
        let _ = a.try_exec("DROP PARTITION FUNCTION mp_pf").await;

        // A backup with other data, put back between the runs. Taking the
        // database offline first sets its write counters back to nothing.
        let b = second(&a).await;
        a.exec("DROP TABLE IF EXISTS mp_hard").await;
        both(
            &a,
            &b,
            "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))",
        )
        .await;
        both(&a, &b, "INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')").await;
        b.exec("UPDATE mp_hard SET note = 'CHANGED' WHERE id = 2")
            .await;
        a.exec(&format!(
            "BACKUP DATABASE {TWO} TO DISK = '{TWO}.bak' WITH INIT, FORMAT"
        ))
        .await;
        b.exec("UPDATE mp_hard SET note = 'b' WHERE id = 2").await;
        let bounce = format!(
            "ALTER DATABASE {TWO} SET OFFLINE WITH ROLLBACK IMMEDIATE; ALTER DATABASE {TWO} SET ONLINE"
        );
        a.side.queries.evict_profile(&b.side.profile);
        a.exec(&bounce).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        let plan = plan_of(&a, &b, "mp_hard").await;
        let header = Header::new(plan.fingerprint(), "a".into(), "b".into());
        let open = |how| Checkpoint::open(&path, &header, "t", how).unwrap();
        let first = go(&plan, &a, &b, open(Existing::Refuse)).await;
        wrong.is_match("SQL Server restore, before", first.as_ref());
        a.side.queries.evict_profile(&b.side.profile);
        a.exec(&format!(
            "ALTER DATABASE {TWO} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; RESTORE DATABASE {TWO} FROM DISK = '{TWO}.bak' WITH REPLACE; ALTER DATABASE {TWO} SET MULTI_USER"
        ))
        .await;
        let after = go(&plan, &a, &b, open(Existing::Resume)).await;
        wrong.no_match("SQL Server restore", after.as_ref());
        a.exec("DROP TABLE mp_hard").await;
        drop_second(&a).await;
    }
    if let Some(a) = find(Dialect::MySql) {
        let b = second(&a).await;
        sneaked(&mut wrong, "MySQL drop and recreate", (&a, &b), "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20));; INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')", &[
            "DROP TABLE mp_hard",
            "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))",
            "INSERT INTO mp_hard VALUES (1, 'a'), (2, 'CHANGED')",
        ])
        .await;
        sneaked(&mut wrong, "MySQL partition exchange", (&a, &b), "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20)) PARTITION BY RANGE (id) (PARTITION p0 VALUES LESS THAN (2), PARTITION p1 VALUES LESS THAN (9));; CREATE TABLE mp_stage (id int PRIMARY KEY, note varchar(20));; INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b');; INSERT INTO mp_stage VALUES (2, 'CHANGED')", &[
            "ALTER TABLE mp_hard EXCHANGE PARTITION p1 WITH TABLE mp_stage",
        ])
        .await;
        sneaked(
            &mut wrong,
            "MySQL emptied and filled again",
            (&a, &b),
            "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20));; INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')",
            &[
                "TRUNCATE TABLE mp_hard",
                "INSERT INTO mp_hard VALUES (1, 'a'), (2, 'CHANGED')",
            ],
        )
        .await;
        let parent = "CREATE TABLE mp_stage (id int PRIMARY KEY);; CREATE TABLE mp_hard (id int PRIMARY KEY, note int, FOREIGN KEY (note) REFERENCES mp_stage (id) ON DELETE SET NULL);; INSERT INTO mp_stage VALUES (1), (2);; INSERT INTO mp_hard VALUES (1, 1), (2, 2)";
        sneaked(
            &mut wrong,
            "MySQL change through a foreign key",
            (&a, &b),
            parent,
            &["DELETE FROM mp_stage WHERE id = 2"],
        )
        .await;
        for table in ["mp_hard", "mp_stage"] {
            let _ = a.try_exec(&format!("DROP TABLE {table}")).await;
        }
        drop_second(&a).await;
    }
    if let Some(a) = find(Dialect::Postgres) {
        let b = second(&a).await;
        sneaked(&mut wrong, "PostgreSQL partition swap", (&a, &b), "CREATE TABLE mp_hard (id int PRIMARY KEY, note text) PARTITION BY RANGE (id);; CREATE TABLE mp_out PARTITION OF mp_hard FOR VALUES FROM (1) TO (9);; CREATE TABLE mp_stage (id int PRIMARY KEY, note text);; INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b');; INSERT INTO mp_stage VALUES (1, 'a'), (2, 'CHANGED')", &[
            "ALTER TABLE mp_hard DETACH PARTITION mp_out",
            "ALTER TABLE mp_hard ATTACH PARTITION mp_stage FOR VALUES FROM (1) TO (9)",
        ])
        .await;
        for table in ["mp_hard", "mp_stage", "mp_out"] {
            let _ = a.try_exec(&format!("DROP TABLE {table}")).await;
        }
        drop_second(&a).await;
    }
    if let (Some(a), Some(b)) = (find(Dialect::Postgres), find(Dialect::Oracle)) {
        for table in ["mp_hard", "mp_stage"] {
            let _ = a.try_exec(&format!("DROP TABLE {table}")).await;
            let _ = b.try_exec(&format!("DROP TABLE {table} PURGE")).await;
        }
        a.exec("CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))")
            .await;
        a.exec("INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b'), (11, 'c')")
            .await;
        // Written before the main table, so the newest change stays elsewhere.
        for sql in [
            "CREATE TABLE mp_stage (id NUMBER(10) NOT NULL, note VARCHAR2(20))",
            "INSERT INTO mp_stage VALUES (1, 'a')",
            "INSERT INTO mp_stage VALUES (2, 'CHANGED')",
            "CREATE TABLE mp_hard (id NUMBER(10) NOT NULL, note VARCHAR2(20)) PARTITION BY RANGE (id) (PARTITION p0 VALUES LESS THAN (10), PARTITION p1 VALUES LESS THAN (99))",
            "INSERT INTO mp_hard VALUES (1, 'a')",
            "INSERT INTO mp_hard VALUES (2, 'b')",
            "INSERT INTO mp_hard VALUES (11, 'c')",
        ] {
            b.exec(sql).await;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        let mut plan = plan_of(&a, &b, "mp_hard").await;
        accept_redaction(&mut plan, &a, &b);
        let header = Header::new(plan.fingerprint(), "a".into(), "b".into());
        let open = |how| Checkpoint::open(&path, &header, "t", how).unwrap();
        let first = go(&plan, &a, &b, open(Existing::Refuse)).await;
        wrong.is_match("Oracle partition exchange, before", first.as_ref());
        b.exec("ALTER TABLE mp_hard EXCHANGE PARTITION p0 WITH TABLE mp_stage")
            .await;
        let after = go(&plan, &a, &b, open(Existing::Resume)).await;
        wrong.no_match("Oracle partition exchange", after.as_ref());
        a.exec("DROP TABLE mp_hard").await;
        b.exec("DROP TABLE mp_hard PURGE").await;
        b.exec("DROP TABLE mp_stage PURGE").await;
    }
    wrong.done();
}

/// A change made before the check began, committed while it reads.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_transaction_is_not_a_quiet_table() {
    let mut wrong = Wrong::default();
    for dialect in [Dialect::SqlServer, Dialect::MySql, Dialect::Postgres] {
        let Some(a) = find(dialect) else { continue };
        let b = second(&a).await;
        if dialect == Dialect::SqlServer {
            // Readers see the last committed version instead of waiting.
            a.exec(&format!(
                "ALTER DATABASE {TWO} SET READ_COMMITTED_SNAPSHOT ON"
            ))
            .await;
        }
        let _ = a.try_exec("DROP TABLE mp_hard").await;
        both(
            &a,
            &b,
            "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))",
        )
        .await;
        let rows: Vec<String> = (1..=400).map(|i| format!("({i}, 'n{i}')")).collect();
        both(
            &a,
            &b,
            &format!("INSERT INTO mp_hard VALUES {}", rows.join(", ")),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;

        let mut plan = plan_of(&a, &b, "mp_hard").await;
        plan.limits.rows_per_range = 50;
        plan.server_checksums = false;
        plan.limits.rows_per_second = 400;
        let q = queries(&b);
        let mut writer = (*b.side.profile).clone();
        writer.block_all_but_select = false;
        let writer = Arc::new(writer);
        q.begin_manual_transaction(&writer, "writer").await.unwrap();
        let mut handle = q
            .execute_in_session(
                &writer,
                Some("writer"),
                "UPDATE mp_hard SET note = 'CHANGED' WHERE id = 5",
                8,
            )
            .await
            .unwrap();
        while handle.events.recv().await.is_some() {}
        let commit = Arc::new(tokio::sync::Notify::new());
        let committed = {
            let (commit, q, writer) = (commit.clone(), q.clone(), writer.clone());
            tokio::spawn(async move {
                commit.notified().await;
                q.end_manual_transaction(&writer, "writer", TransactionEnd::Commit)
                    .await
                    .unwrap();
            })
        };
        let report = run(
            plan,
            a.side.clone(),
            b.side.clone(),
            Checkpoint::none(),
            Earlier::default(),
            CancellationToken::new(),
            Arc::new(move |p| {
                // Row 5 has been read by now.
                if matches!(p, Progress::Rows { rows, .. } if rows >= 200) {
                    commit.notify_one();
                }
            }),
        )
        .await
        .ok();
        wrong.no_match(&format!("{dialect:?} open transaction"), report.as_ref());
        committed.await.unwrap();
        a.exec("DROP TABLE mp_hard").await;
        drop_second(&a).await;
    }
    wrong.done();
}

/// A right to every definition of a SQL Server database can have a hole, and
/// the right itself does not tell. Prints what the server shows in each case.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_a_denied_definition_is_noticed() {
    use sqlly_services::datacompare::proof::catalog::sight_sql;
    use sqlly_services::datacompare::proof::reader::cell;
    const COUNTS: &str = "SELECT (SELECT COUNT(*) FROM sys.security_policies), (SELECT COUNT(*) FROM sys.tables), (SELECT COUNT(*) FROM sys.foreign_keys), (SELECT COUNT(*) FROM sys.database_permissions WHERE state = 'D')";
    async fn row(server: &Server, sql: &str) -> Vec<String> {
        let rows = server
            .side
            .rows("migration-proof-live-setup", sql, &CancellationToken::new())
            .await
            .expect("an answer");
        (0..rows[0].len())
            .map(|at| cell(&rows[0], at).unwrap_or_default())
            .collect()
    }

    let Some(a) = find(Dialect::SqlServer) else {
        return;
    };
    let mut wrong = Wrong::default();
    let password = format!("Mp1!{}", uuid::Uuid::new_v4().simple());
    let b = second(&a).await;
    let _ = a.try_exec(&format!("DROP LOGIN {TWO}")).await;
    a.exec(&format!("CREATE LOGIN {TWO} WITH PASSWORD = '{password}'"))
        .await;
    for sql in [
        &format!("CREATE USER {TWO} FOR LOGIN {TWO}"),
        "CREATE USER mp_other WITHOUT LOGIN",
        "CREATE ROLE mp_role",
        "CREATE ROLE mp_outer",
        "CREATE ROLE mp_foreign",
        &format!("ALTER ROLE mp_role ADD MEMBER {TWO}"),
        "ALTER ROLE mp_outer ADD MEMBER mp_role",
        "ALTER ROLE mp_foreign ADD MEMBER mp_other",
        &format!("GRANT SELECT, VIEW DEFINITION TO {TWO}"),
        "CREATE SCHEMA sec",
        "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))",
        "INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b'), (3, 'HIDDEN')",
        "CREATE TABLE sec.mp_kid (id int PRIMARY KEY, parent int REFERENCES dbo.mp_hard (id))",
        "CREATE FUNCTION sec.mp_f(@id int) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE @id < 3",
        "CREATE SECURITY POLICY sec.mp_policy ADD FILTER PREDICATE sec.mp_f(id) ON dbo.mp_hard WITH (STATE = ON)",
    ] {
        b.exec(sql).await;
    }
    let low = on(&a, TWO, Some((TWO, &password)));
    let sight = |schemas: &[&str]| {
        let schemas: Vec<String> = schemas.iter().map(|s| s.to_string()).collect();
        sight_sql(Dialect::SqlServer, &schemas, false).unwrap()
    };
    let everything = row(&b, COUNTS).await;
    let plain = row(&low, &sight(&[])).await;
    println!("nothing denied: answers {plain:?}, shown {everything:?}");
    assert_eq!(plain, ["0", "1"], "a login with the whole right");

    const SCHEMA: &str = "SCHEMA::sec";
    const POLICY: &str = "OBJECT::sec.mp_policy";
    const FILTERED: &str = "OBJECT::dbo.mp_hard";
    let mut cases = Vec::new();
    for (to, applies) in [
        (TWO, true),
        ("mp_role", true),
        ("mp_outer", true),
        ("public", true),
        ("mp_other", false),
        ("mp_foreign", false),
    ] {
        for on in [SCHEMA, POLICY, FILTERED] {
            cases.push(("VIEW DEFINITION", on, to, applies));
        }
    }
    cases.push(("CONTROL", SCHEMA, TWO, true));
    cases.push(("CONTROL", FILTERED, "mp_role", true));
    // These hide no definition.
    cases.push(("SELECT", SCHEMA, TWO, false));
    cases.push(("ALTER", SCHEMA, TWO, false));
    for (right, on, to, applies) in cases {
        b.exec(&format!("DENY {right} ON {on} TO {to}")).await;
        let shown = row(&low, COUNTS).await;
        for schemas in [&[][..], &["dbo"]] {
            let says = row(&low, &sight(schemas)).await;
            println!(
                "DENY {right} ON {on} TO {to}, {schemas:?}: answers {says:?}; policies, tables, foreign keys, DENY rows shown {shown:?}"
            );
            let wanted = if applies { ["1", "0"] } else { ["0", "1"] };
            if says != wanted {
                wrong
                    .0
                    .push(format!("{right} {on} {to} {schemas:?}: {says:?}"));
            }
            if says[1] == "1" && shown[..3] != everything[..3] {
                wrong.0.push(format!("{right} {on} {to}: hides something"));
            }
        }
        let admin = row(&b, &sight(&[])).await;
        if admin != ["0", "1"] {
            wrong.0.push(format!("dbo, {right} {on} {to}: {admin:?}"));
        }
        b.exec(&format!("REVOKE {right} ON {on} TO {to}")).await;
    }

    // From SQL Server 2022 on, a login may be kept from seeing what is denied to it.
    const SECURITY: &str = "VIEW SECURITY DEFINITION";
    let known = format!(
        "SELECT CASE WHEN HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', '{SECURITY}') IS NULL THEN 0 ELSE 1 END"
    );
    let has_security = row(&b, &known).await == ["1"];
    if has_security {
        for kept_from in [TWO, "mp_role", "public", "mp_other"] {
            b.exec(&format!("DENY {SECURITY} TO {kept_from}")).await;
            for to in ["nobody", TWO, "mp_role", "public"] {
                if to != "nobody" {
                    b.exec(&format!("DENY VIEW DEFINITION ON {SCHEMA} TO {to}"))
                        .await;
                }
                let shown = row(&low, COUNTS).await;
                let says = row(&low, &sight(&[])).await;
                println!(
                    "DENY {SECURITY} TO {kept_from}, schema denied to {to}: answers {says:?}; policies, tables, foreign keys, DENY rows shown {shown:?}"
                );
                let sees = kept_from == "mp_other" && to == "nobody";
                let wanted = if sees { ["0", "1"] } else { ["1", "0"] };
                if says != wanted {
                    wrong
                        .0
                        .push(format!("{SECURITY} {kept_from}, schema {to}: {says:?}"));
                }
                if says[1] == "1" && shown[..3] != everything[..3] {
                    wrong.0.push(format!(
                        "{SECURITY} {kept_from}, schema {to}: hides something"
                    ));
                }
                if to != "nobody" {
                    b.exec(&format!("REVOKE VIEW DEFINITION ON {SCHEMA} TO {to}"))
                        .await;
                }
            }
            b.exec(&format!("REVOKE {SECURITY} TO {kept_from}")).await;
        }
        // Without the right to every definition, reading everything shows the
        // tables too, unless some are denied.
        b.exec(&format!("REVOKE VIEW DEFINITION TO {TWO}")).await;
        for kept_from in ["nobody", TWO] {
            if kept_from != "nobody" {
                b.exec(&format!("DENY {SECURITY} TO {kept_from}")).await;
            }
            for to in ["nobody", TWO] {
                if to != "nobody" {
                    b.exec(&format!("DENY SELECT ON {SCHEMA} TO {to}")).await;
                }
                let shown = row(&low, COUNTS).await;
                let says = row(&low, &sight(&[])).await;
                println!(
                    "SELECT only, DENY {SECURITY} TO {kept_from}, SELECT denied to {to}: answers {says:?}; shown {shown:?}"
                );
                if says[0] == "0" && shown[1] != everything[1] {
                    wrong.0.push(format!(
                        "SELECT only, {SECURITY} {kept_from}: hides a table"
                    ));
                }
                if to != "nobody" {
                    b.exec(&format!("REVOKE SELECT ON {SCHEMA} TO {to}")).await;
                }
            }
            if kept_from != "nobody" {
                b.exec(&format!("REVOKE {SECURITY} TO {kept_from}")).await;
            }
        }
        b.exec(&format!("GRANT VIEW DEFINITION TO {TWO}")).await;
    }

    // What it means for a proof: the target has a third row that nobody sees.
    let _ = a.try_exec("DROP TABLE mp_hard").await;
    a.exec("CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))")
        .await;
    a.exec("INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')")
        .await;
    for on in [SCHEMA, POLICY] {
        b.exec(&format!("DENY VIEW DEFINITION ON {on} TO {TWO}"))
            .await;
        wrong.no_match(
            &format!("a policy hidden by a DENY on {on}"),
            one(&a, &low).await.as_ref(),
        );
        b.exec(&format!("REVOKE VIEW DEFINITION ON {on} TO {TWO}"))
            .await;
    }
    if has_security {
        b.exec(&format!("DENY {SECURITY} TO {TWO}")).await;
        b.exec(&format!("DENY VIEW DEFINITION ON {SCHEMA} TO {TWO}"))
            .await;
        wrong.no_match(
            "a policy hidden by a DENY that is hidden too",
            one(&a, &low).await.as_ref(),
        );
        b.exec(&format!("REVOKE VIEW DEFINITION ON {SCHEMA} TO {TWO}"))
            .await;
        b.exec(&format!("REVOKE {SECURITY} TO {TWO}")).await;
    }
    b.exec("DROP SECURITY POLICY sec.mp_policy").await;
    b.exec("DELETE FROM mp_hard WHERE id = 3").await;
    b.exec("DENY VIEW DEFINITION ON SCHEMA::sec TO mp_other")
        .await;
    wrong.is_match(
        "no policy, and a DENY for somebody else",
        one(&a, &low).await.as_ref(),
    );
    a.exec("DROP TABLE mp_hard").await;
    a.side.queries.evict_profile(&low.side.profile);
    drop_second(&a).await;
    a.exec(&format!("DROP LOGIN {TWO}")).await;
    wrong.done();
}

#[tokio::test(flavor = "multi_thread")]
async fn hidden_values_and_rows_never_match() {
    let mut wrong = Wrong::default();
    let password = format!("Mp1!{}", uuid::Uuid::new_v4().simple());
    if let Some(a) = find(Dialect::SqlServer) {
        let b = second(&a).await;
        let _ = a.try_exec(&format!("DROP LOGIN {TWO}")).await;
        a.exec(&format!("CREATE LOGIN {TWO} WITH PASSWORD = '{password}'"))
            .await;
        b.exec(&format!("CREATE USER {TWO} FOR LOGIN {TWO}")).await;
        b.exec(&format!("GRANT SELECT TO {TWO}")).await;
        let low = on(&a, TWO, Some((TWO, &password)));

        let _ = a.try_exec("DROP TABLE mp_hard").await;
        a.exec("CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))")
            .await;
        a.exec("INSERT INTO mp_hard VALUES (1, 'xxxx'), (2, 'xxxx')")
            .await;
        b.exec("CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20) MASKED WITH (FUNCTION = 'default()'))").await;
        b.exec("INSERT INTO mp_hard VALUES (1, 'real one'), (2, 'real two')")
            .await;
        wrong.no_match(
            "SQL Server masked column, plain login",
            one(&a, &low).await.as_ref(),
        );
        b.exec(&format!("GRANT VIEW DEFINITION TO {TWO}")).await;
        wrong.no_match(
            "SQL Server masked column, login that sees the mask",
            one(&a, &low).await.as_ref(),
        );
        a.exec("UPDATE mp_hard SET note = CASE id WHEN 1 THEN 'real one' ELSE 'real two' END")
            .await;
        b.exec(&format!("GRANT UNMASK TO {TWO}")).await;
        wrong.is_match(
            "SQL Server masked column, login that may see it",
            one(&a, &low).await.as_ref(),
        );
        a.exec("UPDATE mp_hard SET note = 'xxxx'").await;
        b.exec(&format!("DENY UNMASK ON dbo.mp_hard(note) TO {TWO}"))
            .await;
        wrong.no_match(
            "SQL Server masked column, denied below the right to the database",
            one(&a, &low).await.as_ref(),
        );

        both(&a, &b, "DROP TABLE mp_hard").await;
        both(
            &a,
            &b,
            "CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))",
        )
        .await;
        a.exec("INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')")
            .await;
        b.exec("INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b'), (3, 'HIDDEN')")
            .await;
        b.exec("CREATE FUNCTION dbo.mp_f(@id int) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE @id < 3 OR USER_NAME() = 'dbo'").await;
        b.exec("CREATE SECURITY POLICY mp_policy ADD FILTER PREDICATE dbo.mp_f(id) ON dbo.mp_hard WITH (STATE = ON)").await;
        wrong.no_match(
            "SQL Server row security, login that sees the policy",
            one(&a, &low).await.as_ref(),
        );
        b.exec(&format!("REVOKE VIEW DEFINITION TO {TWO}")).await;
        wrong.no_match(
            "SQL Server row security, plain login",
            one(&a, &low).await.as_ref(),
        );
        a.exec("DROP TABLE mp_hard").await;
        a.side.queries.evict_profile(&low.side.profile);
        drop_second(&a).await;
        a.exec(&format!("DROP LOGIN {TWO}")).await;
    }
    if let Some(a) = find(Dialect::Postgres) {
        let b = second(&a).await;
        let _ = a.try_exec(&format!("DROP ROLE {TWO}")).await;
        a.exec(&format!("CREATE ROLE {TWO} LOGIN PASSWORD '{password}'"))
            .await;
        let low = on(&a, TWO, Some((TWO, &password)));
        let _ = a.try_exec("DROP TABLE mp_hard").await;
        both(
            &a,
            &b,
            "CREATE TABLE mp_hard (id int PRIMARY KEY, note text)",
        )
        .await;
        a.exec("INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')")
            .await;
        b.exec("INSERT INTO mp_hard VALUES (1, 'a'), (2, 'b')")
            .await;
        b.exec(&format!("GRANT SELECT ON mp_hard TO {TWO}")).await;
        wrong.is_match("PostgreSQL plain login", one(&a, &low).await.as_ref());
        b.exec("INSERT INTO mp_hard VALUES (3, 'HIDDEN')").await;
        b.exec("ALTER TABLE mp_hard ENABLE ROW LEVEL SECURITY")
            .await;
        b.exec("CREATE POLICY mp_policy ON mp_hard USING (id < 3)")
            .await;
        wrong.no_match("PostgreSQL row security", one(&a, &low).await.as_ref());
        a.exec("DROP TABLE mp_hard").await;
        a.side.queries.evict_profile(&low.side.profile);
        drop_second(&a).await;
        a.exec(&format!("DROP ROLE {TWO}")).await;

        // Made for this test by the administrator of the demo server.
        if let Some(oracle) = find(Dialect::Oracle) {
            let other = Server {
                side: oracle.side.clone(),
                schemas: vec!["MIGRATION_PROOF_B".into()],
            };
            for (table, note) in [("mp_rows", None), ("mp_redacted", Some(" "))] {
                let rows = oracle
                    .side
                    .rows(
                        "migration-proof-live-setup",
                        &format!("SELECT id, note FROM MIGRATION_PROOF_B.{table}"),
                        &CancellationToken::new(),
                    )
                    .await
                    .expect("the prepared Oracle tables");
                let _ = a.try_exec(&format!("DROP TABLE {table}")).await;
                a.exec(&format!(
                    "CREATE TABLE {table} (id int PRIMARY KEY, note varchar(50))"
                ))
                .await;
                for row in &rows {
                    let cell = |at| sqlly_services::datacompare::proof::reader::cell(row, at);
                    let text = note.map_or_else(|| cell(1).unwrap_or_default(), str::to_string);
                    a.exec(&format!(
                        "INSERT INTO {table} VALUES ({}, '{text}')",
                        cell(0).unwrap()
                    ))
                    .await;
                }
                let plan = plan_of(&a, &other, table).await;
                let report = go(&plan, &a, &other, (Checkpoint::none(), Earlier::default())).await;
                wrong.no_match(&format!("Oracle {table}"), report.as_ref());
                a.exec(&format!("DROP TABLE {table}")).await;
            }
        }
    }
    wrong.done();
}

#[tokio::test(flavor = "multi_thread")]
async fn columns_and_schemas_nobody_mentioned_are_not_forgotten() {
    let mut wrong = Wrong::default();
    if let Some(a) = find(Dialect::MySql) {
        let b = second(&a).await;
        let _ = a.try_exec("DROP TABLE mp_hard").await;
        both(
            &a,
            &b,
            "CREATE TABLE mp_hard (id int PRIMARY KEY, secret int INVISIBLE)",
        )
        .await;
        a.exec("INSERT INTO mp_hard (id, secret) VALUES (1, 1)")
            .await;
        b.exec("INSERT INTO mp_hard (id, secret) VALUES (1, 2)")
            .await;
        wrong.no_match("MySQL invisible column", one(&a, &b).await.as_ref());
        a.exec("DROP TABLE mp_hard").await;
        drop_second(&a).await;
    }
    if let (Some(oracle), Some(pg)) = (find(Dialect::Oracle), find(Dialect::Postgres)) {
        let _ = oracle.try_exec("DROP TABLE mp_hard PURGE").await;
        let _ = pg.try_exec("DROP TABLE mp_hard").await;
        oracle
            .exec("CREATE TABLE mp_hard (id NUMBER(10) PRIMARY KEY, secret NUMBER(10) INVISIBLE)")
            .await;
        oracle
            .exec("INSERT INTO mp_hard (id, secret) VALUES (1, 1)")
            .await;
        pg.exec("CREATE TABLE mp_hard (id int PRIMARY KEY)").await;
        pg.exec("INSERT INTO mp_hard VALUES (1)").await;
        wrong.no_match("Oracle invisible column", one(&oracle, &pg).await.as_ref());

        // No schema given: tables of the other schema belong to the check.
        let everything = Server {
            side: oracle.side.clone(),
            schemas: Vec::new(),
        };
        let report = one(&everything, &pg).await.expect("a report");
        let named = |name: &str| {
            report.tables.iter().any(|t| {
                t.source
                    .as_ref()
                    .is_some_and(|s| s.schema == "MIGRATION_PROOF_B" && s.table == name)
            })
        };
        // A login that may not read it is not told about the table; then the
        // report has to say that some may be missing.
        let said = report.doubts().iter().any(|d| {
            d.about == sqlly_services::datacompare::proof::doubt::DoubtAbout::MissingTables
                && !d.accepted
        });
        println!(
            "Oracle second schema listed: {}, tables may be missing: {said}",
            named("MP_SECOND")
        );
        if !(named("MP_SECOND") || said) || report.outcome == Outcome::Matched {
            wrong.0.push("Oracle second schema".into());
        }
        oracle.exec("DROP TABLE mp_hard PURGE").await;
        pg.exec("DROP TABLE mp_hard").await;
    }
    wrong.done();
}

/// Two saved connections, one database: comparing it with itself proves
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_does_not_match_itself() {
    let mut wrong = Wrong::default();
    for a in servers() {
        let dialect = a.side.dialect;
        let _ = a.try_exec("DROP TABLE mp_hard").await;
        a.exec("CREATE TABLE mp_hard (id int PRIMARY KEY)").await;
        a.exec("INSERT INTO mp_hard VALUES (1)").await;
        let mut profile = (*a.side.profile).clone();
        profile.id = ConnectionProfile::sql_login("x", "x", "x", secret("x")).id;
        profile.name = "another name".into();
        profile.server = "localhost".into();
        let b = Server {
            side: Side::new(profile, queries(&a), MaskingRules::default()).unwrap(),
            schemas: a.schemas.clone(),
        };
        assert_ne!(a.side.profile.server, b.side.profile.server);
        wrong.no_match(
            &format!("{dialect:?} through two connections"),
            one(&a, &b).await.as_ref(),
        );
        a.exec("DROP TABLE mp_hard").await;
    }
    wrong.done();
}

/// The row limit holds for checksums too, not only for rows sent to SQLly.
#[tokio::test(flavor = "multi_thread")]
async fn the_row_limit_slows_checksums() {
    let Some(a) = find(Dialect::Postgres) else {
        return;
    };
    let b = second(&a).await;
    let _ = a.try_exec("DROP TABLE mp_hard").await;
    both(&a, &b, "CREATE TABLE mp_hard (id int PRIMARY KEY)").await;
    both(
        &a,
        &b,
        "INSERT INTO mp_hard SELECT generate_series(1, 2000)",
    )
    .await;
    let mut plan = plan_of(&a, &b, "mp_hard").await;
    plan.limits.rows_per_range = 100;
    plan.limits.rows_per_second = 500;
    let started = std::time::Instant::now();
    let report = go(&plan, &a, &b, (Checkpoint::none(), Earlier::default()))
        .await
        .unwrap();
    let table = planned(&report).next().unwrap().clone();
    a.exec("DROP TABLE mp_hard").await;
    drop_second(&a).await;
    assert_eq!(table.verdict, Verdict::Matched);
    assert!(
        table.ranges_by_checksum > 15,
        "{}",
        table.ranges_by_checksum
    );
    let took = started.elapsed();
    println!("2,000 rows at 500 a second took {took:?}");
    assert!(took.as_secs_f64() > 3.5, "{took:?}");
}

/// Types only their own engine knows: the same values match, and a difference
/// their usual text leaves out is found.
#[tokio::test(flavor = "multi_thread")]
async fn values_of_one_engine_are_compared_exactly() {
    let mut wrong = Wrong::default();
    for (dialect, cases) in [
        (
            Dialect::Postgres,
            &[
                (
                    "double precision[]",
                    "ARRAY[0.1::float8 + 0.2::float8]",
                    "ARRAY[0.3::float8]",
                ),
                (
                    "point",
                    "point(0.1::float8 + 0.2::float8, 1)",
                    "point(0.3, 1)",
                ),
                ("interval", "interval '1 day'", "interval '24 hours'"),
                ("interval", "interval '1.000001 s'", "interval '1.000002 s'"),
                (
                    "tstzrange",
                    "'[2024-01-01 00:00+00,2024-01-02 00:00+00)'",
                    "'[2024-01-01 00:00+00,2024-01-02 00:00+00]'",
                ),
                ("tstzrange", "'empty'", "'(,)'"),
                ("int4range", "'[1,5)'", "'[1,6)'"),
                (
                    "mp_mood[]",
                    "ARRAY['sad','ok']::mp_mood[]",
                    "ARRAY['ok','sad']::mp_mood[]",
                ),
                ("inet", "'10.0.0.1/8'", "'10.0.0.1/9'"),
                ("bit varying(9)", "B'0'", "B'00'"),
                ("money", "'1.23'", "'1.24'"),
                (
                    "date[]",
                    "ARRAY[date '2024-01-02']",
                    "ARRAY[date '2024-02-01']",
                ),
                ("time with time zone", "'10:00+01'", "'09:00+00'"),
            ][..],
        ),
        (
            Dialect::MySql,
            &[
                (
                    "point",
                    "ST_GeomFromText('POINT(1 2)', 0)",
                    "ST_GeomFromText('POINT(1 2)', 3857)",
                ),
                (
                    "geometry",
                    "ST_GeomFromText('POINT(1 2)')",
                    "ST_GeomFromText('POINT(1 3)')",
                ),
            ],
        ),
        (Dialect::SqlServer, &[("hierarchyid", "'/1/2/'", "'/1/3/'")]),
    ] {
        let Some(a) = find(dialect) else { continue };
        let b = second(&a).await;
        if dialect == Dialect::Postgres {
            for server in [&a, &b] {
                let _ = server.try_exec("DROP TABLE mp_hard").await;
                let _ = server.try_exec("DROP TYPE mp_mood").await;
                server
                    .exec("CREATE TYPE mp_mood AS ENUM ('sad', 'ok')")
                    .await;
            }
        }
        for (ty, left, right) in cases {
            for other in [left, right] {
                for (server, value) in [(&a, left), (&b, other)] {
                    let _ = server.try_exec("DROP TABLE mp_hard").await;
                    server
                        .exec(&format!(
                            "CREATE TABLE mp_hard (id int PRIMARY KEY, v {ty})"
                        ))
                        .await;
                    server
                        .exec(&format!("INSERT INTO mp_hard VALUES (1, {value})"))
                        .await;
                }
                let report = one(&a, &b).await;
                let what = format!("{dialect:?} {ty} {left} / {other}");
                if left == other {
                    wrong.is_match(&what, report.as_ref());
                } else {
                    let found = report.as_ref().map(verdict);
                    println!("{what}: {found:?}");
                    if found != Some(Verdict::Different) {
                        wrong.0.push(what);
                    }
                }
            }
        }
        a.exec("DROP TABLE mp_hard").await;
        if dialect == Dialect::Postgres {
            a.exec("DROP TYPE mp_mood").await;
        }
        drop_second(&a).await;
    }
    wrong.done();
}

/// A login that may not see whether Oracle redacts values: the findings are
/// shown, the match is withheld, and only the plan's own acceptance gives it.
#[tokio::test(flavor = "multi_thread")]
async fn oracle_redaction_in_doubt_withholds_the_match_only() {
    use sqlly_services::datacompare::proof::doubt::{DoubtAbout, acceptances};
    use sqlly_services::datacompare::proof::render;
    let (Some(oracle), Some(pg)) = (find(Dialect::Oracle), find(Dialect::Postgres)) else {
        return;
    };
    let _ = oracle.try_exec("DROP TABLE mp_hard PURGE").await;
    let _ = pg.try_exec("DROP TABLE mp_hard").await;
    for (server, ty) in [(&oracle, "NUMBER(10)"), (&pg, "int")] {
        server
            .exec(&format!(
                "CREATE TABLE mp_hard (id {ty} PRIMARY KEY, n {ty})"
            ))
            .await;
        server.exec("INSERT INTO mp_hard VALUES (1, 1)").await;
    }
    let none = || (Checkpoint::none(), Earlier::default());
    let mut plan = plan_of(&oracle, &pg, "mp_hard").await;
    let report = go(&plan, &oracle, &pg, none()).await.unwrap();
    println!("{}", render::text(&report));
    let in_doubt = report
        .doubts()
        .iter()
        .any(|d| d.about == DoubtAbout::Redaction);
    if !in_doubt {
        println!("this login sees the redaction policies");
        assert_eq!(verdict(&report), Verdict::Matched);
    } else {
        assert_eq!(verdict(&report), Verdict::NotChecked);
        assert_eq!(planned(&report).next().unwrap().counts.equal, 1);
        assert_ne!(report.outcome, Outcome::Matched);
        let text = render::text(&report);
        assert!(text.contains("GRANT SELECT ON SYS.REDACTION_COLUMNS TO MIGRATION_PROOF;"));

        // Accepted for another service of the same saved connection: no effect.
        let mut elsewhere = (*oracle.side.profile).clone();
        elsewhere.database = Some("another".into());
        let keys = |oracle: &ConnectionProfile| {
            acceptances(DoubtAbout::Redaction, oracle, &pg.side.profile)
        };
        plan.set_accepted(&keys(&elsewhere), true);
        let report = go(&plan, &oracle, &pg, none()).await.unwrap();
        assert_eq!(verdict(&report), Verdict::NotChecked);
        plan.set_accepted(&keys(&oracle.side.profile), true);
        let report = go(&plan, &oracle, &pg, none()).await.unwrap();
        assert_eq!(verdict(&report), Verdict::Matched, "{report:#?}");
        assert!(render::text(&report).contains("ACCEPTED, NOT VERIFIED"));

        plan.set_accepted(&keys(&oracle.side.profile), false);
        pg.exec("UPDATE mp_hard SET n = 2").await;
        let report = go(&plan, &oracle, &pg, none()).await.unwrap();
        assert_eq!(verdict(&report), Verdict::Different);
    }
    oracle.exec("DROP TABLE mp_hard PURGE").await;
    pg.exec("DROP TABLE mp_hard").await;
}

/// A login that may only read reaches a match on an idle database, with
/// nothing to accept, whatever its own session settings are.
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_login_reaches_a_match_without_accepting_anything() {
    let mut wrong = Wrong::default();
    let password = format!("Mp1!{}", uuid::Uuid::new_v4().simple());
    for dialect in [Dialect::SqlServer, Dialect::Postgres, Dialect::MySql] {
        let Some(a) = find(dialect) else { continue };
        let b = second(&a).await;
        // A test that failed leaves its tables, and those are not in the plan.
        for table in [
            "mp_hard",
            "mp_sums",
            "mp_out",
            "mp_stage",
            "mp_live_child",
            "mp_live",
            "mp_snap1",
            "mp_snap2",
        ] {
            let _ = a.try_exec(&format!("DROP TABLE {table}")).await;
        }
        let (columns, values) = match dialect {
            Dialect::Postgres => (
                "id int PRIMARY KEY, d date[], f double precision[], r tstzrange, m timestamptz, i interval",
                "1, ARRAY[date '2024-01-02'], ARRAY[0.1::float8 + 0.2::float8], '[2024-01-01 00:00+00,2024-01-02 00:00+00)', '2024-01-02 03:04:05.123456+00', interval '1 mon 2 days 03:04:05.5'",
            ),
            _ => (
                "id int PRIMARY KEY, d date, f float, r datetime, m decimal(20,5), i varchar(20)",
                "1, '2024-02-01', 0.5, '2024-02-01T10:00:01', 1.5, 'a'",
            ),
        };
        for server in [&a, &b] {
            server
                .exec(&format!("CREATE TABLE mp_hard ({columns})"))
                .await;
            server
                .exec(&format!("INSERT INTO mp_hard VALUES ({values})"))
                .await;
        }
        let remove = match dialect {
            Dialect::SqlServer => format!("DROP LOGIN {TWO}"),
            Dialect::Postgres => format!("DROP ROLE {TWO}"),
            _ => format!("DROP USER {TWO}"),
        };
        let _ = a.try_exec(&remove).await;
        match dialect {
            Dialect::SqlServer => {
                a.exec(&format!(
                    "CREATE LOGIN {TWO} WITH PASSWORD = '{password}', DEFAULT_LANGUAGE = German"
                ))
                .await;
                b.exec(&format!("CREATE USER {TWO} FOR LOGIN {TWO}")).await;
                b.exec(&format!("GRANT SELECT TO {TWO}")).await;
            }
            Dialect::Postgres => {
                a.exec(&format!("CREATE ROLE {TWO} LOGIN PASSWORD '{password}'"))
                    .await;
                for setting in [
                    "DateStyle = 'German, DMY'",
                    "IntervalStyle = 'iso_8601'",
                    "extra_float_digits = 0",
                    "TimeZone = 'Asia/Tokyo'",
                ] {
                    a.exec(&format!("ALTER ROLE {TWO} SET {setting}")).await;
                }
                b.exec(&format!("GRANT SELECT ON mp_hard TO {TWO}")).await;
            }
            _ => {
                a.exec(&format!("CREATE USER {TWO} IDENTIFIED BY '{password}'"))
                    .await;
                a.exec(&format!("GRANT SELECT ON {TWO}.* TO {TWO}")).await;
            }
        }
        let mut low = on(&a, TWO, Some((TWO, &password)));
        if dialect == Dialect::Postgres {
            // For SELECT alone, the check may not set how values are written,
            // and this login has it set differently.
            let report = one(&a, &low).await;
            wrong.no_match("other settings, SELECT only", report.as_ref());
            Arc::make_mut(&mut low.side.profile).block_all_but_select = false;
        }
        let report = one(&a, &low).await;
        let what = format!("{dialect:?} ordinary login");
        wrong.is_match(&what, report.as_ref());
        if let Some(report) = &report {
            println!("{what}: {:?}, doubts {:?}", report.outcome, report.doubts());
            if report.outcome != Outcome::Matched || !report.doubts().is_empty() {
                let others: Vec<_> = report
                    .tables
                    .iter()
                    .filter(|t| t.verdict != Verdict::Matched)
                    .map(|t| (&t.source, &t.target, &t.not_run))
                    .collect();
                wrong.0.push(format!(
                    "{what} left something open: {others:?}, {:?} {:?}",
                    report.structure_status, report.structure
                ));
            }
        }
        a.exec("DROP TABLE mp_hard").await;
        a.side.queries.evict_profile(&low.side.profile);
        drop_second(&a).await;
        a.exec(&remove).await;
    }
    wrong.done();
}

/// Nearly every row in one stretch of the key: the limit holds all the same.
#[tokio::test(flavor = "multi_thread")]
async fn the_row_limit_holds_for_uneven_keys() {
    let Some(a) = find(Dialect::Postgres) else {
        return;
    };
    let b = second(&a).await;
    let _ = a.try_exec("DROP TABLE mp_hard").await;
    both(&a, &b, "CREATE TABLE mp_hard (id bigint PRIMARY KEY)").await;
    both(
        &a,
        &b,
        "INSERT INTO mp_hard SELECT generate_series(1, 2000) UNION ALL SELECT 1000000000000",
    )
    .await;
    let mut plan = plan_of(&a, &b, "mp_hard").await;
    plan.limits.rows_per_range = 100;
    plan.limits.rows_per_second = 500;
    let started = std::time::Instant::now();
    let report = go(&plan, &a, &b, (Checkpoint::none(), Earlier::default()))
        .await
        .unwrap();
    let took = started.elapsed();
    a.exec("DROP TABLE mp_hard").await;
    drop_second(&a).await;
    assert_eq!(verdict(&report), Verdict::Matched);
    println!("2,001 uneven rows at 500 a second took {took:?}");
    assert!(took.as_secs_f64() > 3.5, "{took:?}");
}

/// Every file this process may still open, until dropped. A socket is one. The
/// soft limit goes down to a Mac's default first, every time, because Oracle's
/// client raises it; the hard one stays, as it does for an app.
#[cfg(unix)]
struct NoFilesLeft {
    held: Vec<std::fs::File>,
    before: rustix::process::Rlimit,
}

#[cfg(unix)]
impl NoFilesLeft {
    fn take() -> Self {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let before = getrlimit(Resource::Nofile);
        let low = Rlimit {
            current: Some(256),
            maximum: before.maximum,
        };
        setrlimit(Resource::Nofile, low).expect("a lower limit");
        let open = |_| std::fs::File::open("/dev/null").ok();
        let held = (0..256).map_while(open).collect();
        Self { held, before }
    }

    /// A connection that was still closing gives its files back.
    fn again(&mut self) {
        while let Ok(file) = std::fs::File::open("/dev/null") {
            self.held.push(file);
        }
    }
}

#[cfg(unix)]
impl Drop for NoFilesLeft {
    fn drop(&mut self) {
        self.held.clear();
        let _ = rustix::process::setrlimit(rustix::process::Resource::Nofile, self.before);
    }
}

/// The computer allows no more connections while a table is being read: once
/// the reason why a deleted row was not found. Forced on real drivers, in the
/// middle of the table every time.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn no_files_left_in_the_middle_of_a_table() {
    let servers = servers();
    for a in &servers {
        for b in &servers {
            let (x, y) = (a.side.dialect, b.side.dialect);
            if x == y {
                continue;
            }
            for planted in [true, false] {
                for server in [a, b] {
                    let _ = server.try_exec("DROP TABLE mp_hard").await;
                    server
                        .exec("CREATE TABLE mp_hard (id int PRIMARY KEY, note varchar(20))")
                        .await;
                    let rows: Vec<String> =
                        (1..=400).map(|i| format!("({i}, 'note {i}')")).collect();
                    server
                        .exec(&format!("INSERT INTO mp_hard VALUES {}", rows.join(", ")))
                        .await;
                }
                if planted {
                    b.exec("UPDATE mp_hard SET note = 'other' WHERE id = 5")
                        .await;
                    b.exec("DELETE FROM mp_hard WHERE id = 397").await;
                }
                let mut plan = plan_of(a, b, "mp_hard").await;
                plan.limits.rows_per_range = 50;
                plan.server_checksums = false;
                accept_redaction(&mut plan, a, b);
                let held = Arc::new(std::sync::Mutex::new(None));
                let holder = held.clone();
                let report = run(
                    plan,
                    a.side.clone(),
                    b.side.clone(),
                    Checkpoint::none(),
                    Earlier::default(),
                    CancellationToken::new(),
                    Arc::new(move |p| {
                        // Past the second of eight ranges.
                        if matches!(p, Progress::Rows { rows, .. } if rows > 250) {
                            let mut held = holder.lock().unwrap();
                            held.get_or_insert_with(NoFilesLeft::take).again();
                        }
                    }),
                )
                .await;
                let was_held = held.lock().unwrap().take().is_some();
                assert!(was_held, "never held, {x:?} -> {y:?}: {report:#?}");
                let report = report.expect("a report");
                let table = planned(&report).next().expect("the table");
                let context = format!("{x:?} -> {y:?}, planted {planted}");
                println!(
                    "{context}: {:?}, {} of {} ranges, {:?}, {:?}",
                    table.verdict, table.ranges_done, table.ranges, table.counts, table.not_run
                );
                assert_ne!(table.verdict, Verdict::Matched, "{context}: {table:#?}");
                assert_ne!(report.outcome, Outcome::Matched, "{context}");
                // Oracle gets a new connection for every statement.
                if x == Dialect::Oracle || y == Dialect::Oracle {
                    assert!(table.cut_short(), "{context}: {table:#?}");
                }
                if table.cut_short() {
                    let Some(NotRun::Failed { message }) = &table.not_run else {
                        panic!("{context}: {table:#?}");
                    };
                    assert_eq!(table.counts.missing, 0, "the last range is not read");
                    assert_eq!(table.counts.changed, u64::from(planted), "{context}");
                    let text = sqlly_services::datacompare::proof::render::text(&report);
                    assert!(text.contains(message.lines().next().unwrap()), "{text}");
                    assert_eq!(text.contains("at least 1 changed"), planted, "{text}");
                    if planted {
                        println!("{text}");
                    }
                } else {
                    let found = (table.counts.missing, table.counts.changed);
                    let wanted = u64::from(planted);
                    assert_eq!(found, (wanted, wanted), "{context}: {table:#?}");
                }
            }
        }
    }
    for server in &servers {
        let _ = server.try_exec("DROP TABLE mp_hard").await;
    }
}

/// How many connections a server has to this database, not counting the one
/// that asks.
async fn connections(server: &Server) -> i64 {
    let sql = match server.side.dialect {
        Dialect::SqlServer => {
            "SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE database_id = DB_ID() AND is_user_process = 1"
        }
        Dialect::Postgres => {
            "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database()"
        }
        _ => "SELECT COUNT(*) FROM information_schema.processlist WHERE db = DATABASE()",
    };
    let count = server
        .side
        .scalar("migration-proof-live-setup", sql, &CancellationToken::new())
        .await
        .expect("the connections");
    count.expect("a number").parse::<i64>().expect("a number") - 1
}

#[tokio::test(flavor = "multi_thread")]
async fn checks_close_their_connections_on_the_servers() {
    let servers: Vec<Server> = servers()
        .into_iter()
        .filter(|s| s.side.dialect != Dialect::Oracle)
        .collect();
    for pair in servers.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        for server in [a, b] {
            let _ = server.try_exec("DROP TABLE mp_hard").await;
            server
                .exec("CREATE TABLE mp_hard (id int PRIMARY KEY)")
                .await;
            server.exec("INSERT INTO mp_hard VALUES (1)").await;
        }
        let before = (connections(a).await, connections(b).await);
        for _ in 0..10 {
            let report = one(a, b).await.expect("a report");
            assert_eq!(verdict(&report), Verdict::Matched);
        }
        // The servers need a moment to notice.
        let mut after = before;
        for _ in 0..50 {
            after = (connections(a).await, connections(b).await);
            if after.0 <= before.0 && after.1 <= before.1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        println!("connections before {before:?}, after ten checks {after:?}");
        assert!(after.0 <= before.0 && after.1 <= before.1, "{after:?}");
        for server in [a, b] {
            server.exec("DROP TABLE mp_hard").await;
        }
    }
}

/// The app raises its open-file limit, so connections can get file numbers of
/// 1024 and above. Old C code that waits with `select` cannot handle those, and
/// Oracle's client contains such code.
#[tokio::test(flavor = "multi_thread")]
async fn connections_work_above_file_number_1024() {
    sqlly_core::raise_open_file_limit();
    let held: Vec<_> = (0..1_100)
        .map_while(|_| std::fs::File::open("/dev/null").ok())
        .collect();
    if held.len() < 1_100 {
        eprintln!("skipping: the hard limit is too low");
        return;
    }
    let servers = servers();
    for pair in servers.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        for server in [a, b] {
            let _ = server.try_exec("DROP TABLE mp_hard").await;
            server
                .exec("CREATE TABLE mp_hard (id int PRIMARY KEY)")
                .await;
            server.exec("INSERT INTO mp_hard VALUES (1)").await;
        }
        let what = format!("{:?} -> {:?}", a.side.dialect, b.side.dialect);
        let mut plan = plan_of(a, b, "mp_hard").await;
        accept_redaction(&mut plan, a, b);
        let check = go(&plan, a, b, (Checkpoint::none(), Earlier::default()));
        let report = tokio::time::timeout(std::time::Duration::from_secs(120), check)
            .await
            .unwrap_or_else(|_| panic!("{what} hangs"))
            .expect("a report");
        println!("{what}: {:?}", verdict(&report));
        assert_eq!(verdict(&report), Verdict::Matched, "{what}: {report:#?}");
        for server in [a, b] {
            server.exec("DROP TABLE mp_hard").await;
        }
    }
}

/// Connections whose startup SQL makes them show the data as it was at their
/// first statement, on two tables checked one after the other.
fn keep_snapshots(server: &Server, database: &str, login: Option<(&str, &str)>) -> Server {
    let mut out = on(server, database, login);
    let sql = match server.side.dialect {
        Dialect::SqlServer => {
            "SET IMPLICIT_TRANSACTIONS ON; SET TRANSACTION ISOLATION LEVEL SNAPSHOT"
        }
        Dialect::Postgres => "BEGIN ISOLATION LEVEL REPEATABLE READ",
        _ => "SET SESSION transaction_isolation = 'REPEATABLE-READ', SESSION autocommit = 0",
    };
    Arc::make_mut(&mut out.side.profile).startup_sql = Some(sql.into());
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_snapshot_does_not_hide_a_change_in_the_next_table() {
    let mut wrong = Wrong::default();
    let password = format!("Mp1!{}", uuid::Uuid::new_v4().simple());
    for dialect in [Dialect::MySql, Dialect::SqlServer, Dialect::Postgres] {
        let Some(a) = find(dialect) else { continue };
        let b = second(&a).await;
        let first = a.side.profile.database.clone().expect("a database");
        for server in [&a, &b] {
            for table in ["mp_snap1", "mp_snap2"] {
                let _ = server.try_exec(&format!("DROP TABLE {table}")).await;
                server
                    .exec(&format!(
                        "CREATE TABLE {table} (id int PRIMARY KEY, note varchar(20))"
                    ))
                    .await;
                server
                    .exec(&format!(
                        "INSERT INTO {table} VALUES (1, 'a'), (2, 'b'), (3, 'c')"
                    ))
                    .await;
            }
        }
        let remove = match dialect {
            Dialect::SqlServer => format!("DROP LOGIN {TWO}"),
            _ => format!("DROP USER {TWO}"),
        };
        let _ = a.try_exec(&remove).await;
        match dialect {
            Dialect::SqlServer => {
                for database in [first.as_str(), TWO] {
                    a.exec(&format!(
                        "ALTER DATABASE {database} SET ALLOW_SNAPSHOT_ISOLATION ON"
                    ))
                    .await;
                }
                a.exec(&format!("CREATE LOGIN {TWO} WITH PASSWORD = '{password}'"))
                    .await;
                b.exec(&format!("CREATE USER {TWO} FOR LOGIN {TWO}")).await;
                b.exec(&format!("GRANT SELECT TO {TWO}")).await;
            }
            Dialect::MySql => {
                a.exec(&format!("CREATE USER {TWO} IDENTIFIED BY '{password}'"))
                    .await;
                a.exec(&format!("GRANT SELECT ON {TWO}.* TO {TWO}")).await;
            }
            // Its counter is there for every login.
            _ => {}
        }
        let source = keep_snapshots(&a, &first, None);
        let mut logins = vec![("with a counter", None)];
        if dialect != Dialect::Postgres {
            logins.push(("without a counter", Some((TWO, password.as_str()))));
        }
        for (who, login) in logins {
            let target = keep_snapshots(&a, TWO, login);
            for moment in ["nothing", "before the mark", "after the count"] {
                b.exec("DELETE FROM mp_snap2").await;
                b.exec("INSERT INTO mp_snap2 VALUES (1, 'a'), (2, 'b'), (3, 'c')")
                    .await;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let mut plan = draft_plan(
                    (&source.side, source.endpoint()),
                    (&target.side, target.endpoint()),
                    &CancellationToken::new(),
                )
                .await
                .expect("read both catalogs");
                plan.tables
                    .retain(|p| p.source.table.starts_with("mp_snap"));
                plan.tables
                    .sort_by(|x, y| x.source.table.cmp(&y.source.table));
                assert_eq!(plan.tables.len(), 2, "{plan:#?}");
                plan.limits.parallel_tables = 1;
                let writer = Server {
                    side: b.side.clone(),
                    schemas: Vec::new(),
                };
                let changed = std::sync::atomic::AtomicBool::new(false);
                let report = run(
                    plan,
                    source.side.clone(),
                    target.side.clone(),
                    Checkpoint::none(),
                    Earlier::default(),
                    CancellationToken::new(),
                    Arc::new(move |event| {
                        let now = match event {
                            Progress::TableStarted { table: 1 } => moment == "before the mark",
                            Progress::Counted { table: 1, .. } => moment == "after the count",
                            _ => false,
                        };
                        if now && !changed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            tokio::task::block_in_place(|| {
                                tokio::runtime::Handle::current()
                                    .block_on(writer.exec("DELETE FROM mp_snap2 WHERE id = 2"));
                            });
                        }
                    }),
                )
                .await
                .expect("a report");
                let table = planned(&report)
                    .find(|t| t.source.as_ref().is_some_and(|n| n.table == "mp_snap2"))
                    .expect("the second table");
                let what = format!("{dialect:?} {who}, change: {moment}");
                println!(
                    "{what}: {:?}, {:?}, {:?}, {:?}",
                    table.verdict, table.target_activity, table.counts, table.not_run
                );
                if (table.verdict == Verdict::Matched) != (moment == "nothing") {
                    wrong.0.push(format!("{what}: {table:#?}"));
                }
            }
            a.side.queries.evict_profile(&target.side.profile);
        }
        a.side.queries.evict_profile(&source.side.profile);
        for table in ["mp_snap1", "mp_snap2"] {
            a.exec(&format!("DROP TABLE {table}")).await;
        }
        drop_second(&a).await;
        if dialect != Dialect::Postgres {
            a.exec(&remove).await;
        }
    }
    wrong.done();
}

/// A right on `app_db` covers `app1db` too, unless partial revokes are on. The
/// server's setting stays as it is; only the question differs.
#[tokio::test(flavor = "multi_thread")]
async fn mysql_rights_are_patterns_only_when_told_so() {
    use sqlly_services::datacompare::proof::catalog::sight_sql;
    let Some(a) = find(Dialect::MySql) else {
        return;
    };
    let _b = second(&a).await;
    let password = format!("Mp1!{}", uuid::Uuid::new_v4().simple());
    const PLAIN: &str = "migration_proof_two";
    const EXACT: &str = r"migration\_proof\_two";
    const SOME: &str = r"migration\_proof\_tw%";
    const MORE: &str = r"migration\_proof%";
    // A login, its rights, and what is hidden when they are patterns or names.
    type Case = (
        &'static str,
        &'static [(&'static str, &'static str)],
        &'static str,
        &'static str,
    );
    let cases: [Case; 10] = [
        (PLAIN, &[("SELECT", "migration_proof_tw_")], "0", "1"),
        (PLAIN, &[("SELECT", TWO)], "0", "0"),
        (PLAIN, &[("SELECT", EXACT)], "0", "0"),
        (PLAIN, &[("SELECT", r"migration\_proof\_tw_")], "0", "1"),
        // The server uses one of them, and not the sum. Which one differs.
        (PLAIN, &[("SELECT", SOME), ("INSERT", EXACT)], "1", "1"),
        (PLAIN, &[("INSERT", SOME), ("SELECT", EXACT)], "1", "0"),
        (PLAIN, &[("SELECT", SOME), ("INSERT", MORE)], "1", "1"),
        (PLAIN, &[("SELECT", SOME), ("SELECT", MORE)], "0", "1"),
        ("migration@proof.two", &[("SELECT", EXACT)], "0", "0"),
        ("migration'proof", &[("SELECT", EXACT)], "0", "0"),
    ];
    for (name, granted, as_pattern, as_name) in cases {
        let user = format!("'{}'@'%'", name.replace('\'', "''"));
        a.exec(&format!("DROP USER IF EXISTS {user}")).await;
        a.exec(&format!("CREATE USER {user} IDENTIFIED BY '{password}'"))
            .await;
        for (right, on) in granted {
            a.exec(&format!("GRANT {right} ON `{on}`.* TO {user}"))
                .await;
        }
        let low = on(&a, TWO, Some((name, &password)));
        for (patterns, wanted) in [(true, as_pattern), (false, as_name)] {
            let sql = sight_sql(Dialect::MySql, &[TWO.to_string()], patterns).unwrap();
            let hidden = low
                .side
                .scalar(
                    "migration-proof-live-setup",
                    &sql,
                    &CancellationToken::new(),
                )
                .await
                .expect("an answer");
            println!("{name} {granted:?}, patterns {patterns}: {hidden:?}");
            assert_eq!(
                hidden.as_deref(),
                Some(wanted),
                "{name} {granted:?} {patterns}"
            );
        }
        a.side.queries.evict_profile(&low.side.profile);
        a.exec(&format!("DROP USER {user}")).await;
    }
    drop_second(&a).await;
}

/// The number is masked by a rule of the source connection only.
#[tokio::test(flavor = "multi_thread")]
async fn a_masked_automatic_number_is_told_without_its_values() {
    use sqlly_services::datacompare::proof::render;
    use sqlly_services::masking::{MaskRule, RuleScope};
    let Some(mut a) = find(Dialect::Postgres) else {
        return;
    };
    let b = second(&a).await;
    let _ = a.try_exec("DROP TABLE mp_auto").await;
    both(
        &a,
        &b,
        "CREATE TABLE mp_auto (code varchar(9) PRIMARY KEY, id serial, n int)",
    )
    .await;
    both(
        &a,
        &b,
        "INSERT INTO mp_auto VALUES ('a', 8123401, 1), ('b', 8123409, 2)",
    )
    .await;
    b.exec("UPDATE mp_auto SET id = 8123408 WHERE code = 'b'")
        .await;
    b.exec("ALTER SEQUENCE mp_auto_id_seq RESTART WITH 8123400")
        .await;
    for hidden in [false, true] {
        if hidden {
            let mut profile = (*a.side.profile).clone();
            profile.masking.include.push(MaskRule {
                pattern: "mp_auto.id".into(),
                scope: RuleScope::TableDotColumn,
            });
            a.side.profile = Arc::new(profile);
        }
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("run.jsonl");
        let plan = plan_of(&a, &b, "mp_auto").await;
        let header = Header::new(plan.fingerprint(), "a".into(), "b".into());
        let open = Checkpoint::open(&path, &header, "t", Existing::Refuse).unwrap();
        let report = go(&plan, &a, &b, open).await.expect("a report");
        let kinds: Vec<_> = report.structure.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, [FindingKind::AutomaticNumberBehind]);
        assert_eq!(report.outcome, Outcome::Different);
        for written in [
            render::text(&report),
            render::html(&report),
            report.to_json(),
            std::fs::read_to_string(&path).expect("the resume file"),
        ] {
            assert_eq!(written.contains("81234"), !hidden, "{written}");
        }
        let written = render::csv(&report);
        assert!(!hidden || !written.contains("81234"), "{written}");
        println!("hidden {hidden}: {}", report.structure[0].message());
    }
    a.exec("DROP TABLE mp_auto").await;
    drop_second(&a).await;
}

/// How long many small tables take, now that each has its own connections, and
/// how many of those are open at once. Run by name: a measurement.
/// `SQLLY_PROOF_TABLES` says how many tables.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement"]
async fn many_small_tables() {
    let count = std::env::var("SQLLY_PROOF_TABLES").map_or(40, |n| n.parse().expect("a number"));
    let servers: Vec<Server> = servers()
        .into_iter()
        .filter(|s| s.side.dialect != Dialect::Oracle)
        .collect();
    let names =
        |most: usize| -> Vec<String> { (0..most).map(|i| format!("mp_small{i}")).collect() };
    // More than any run makes, in case an earlier one was stopped.
    let drop_all = format!("DROP TABLE IF EXISTS {}", names(300).join(", "));
    let clock = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    for server in &servers {
        println!("{} creating on {:?}", clock(), server.side.dialect);
        server.exec(&drop_all).await;
        for name in names(count) {
            server
                .exec(&format!(
                    "CREATE TABLE {name} (id int PRIMARY KEY, note varchar(20))"
                ))
                .await;
            server
                .exec(&format!("INSERT INTO {name} VALUES (1, 'a'), (2, 'b')"))
                .await;
        }
    }
    for (x, a) in servers.iter().enumerate() {
        for b in &servers[x + 1..] {
            for round in 1..=2 {
                let mut plan = draft_plan(
                    (&a.side, a.endpoint()),
                    (&b.side, b.endpoint()),
                    &CancellationToken::new(),
                )
                .await
                .expect("read both catalogs");
                plan.tables
                    .retain(|p| p.source.table.starts_with("mp_small"));
                assert_eq!(plan.tables.len(), count);
                let before = (connections(a).await, connections(b).await);
                let mut most = before;
                println!(
                    "{} checking {:?} -> {:?}",
                    clock(),
                    a.side.dialect,
                    b.side.dialect
                );
                let started = std::time::Instant::now();
                let check = go(&plan, a, b, (Checkpoint::none(), Earlier::default()));
                tokio::pin!(check);
                let report = loop {
                    tokio::select! {
                        report = &mut check => break report.expect("a report"),
                        () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                            most.0 = most.0.max(connections(a).await);
                            most.1 = most.1.max(connections(b).await);
                        }
                    }
                };
                let took = started.elapsed();
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let after = (connections(a).await, connections(b).await);
                let matched = planned(&report)
                    .filter(|t| t.verdict == Verdict::Matched)
                    .count();
                println!(
                    "{} {:?} -> {:?}, round {round}: {matched} of {count} tables matched in {took:?}; connections before {before:?}, most {most:?}, after {after:?}",
                    clock(),
                    a.side.dialect,
                    b.side.dialect
                );
                assert_eq!(matched, count);
            }
        }
    }
    for server in &servers {
        server.exec(&drop_all).await;
    }
    println!("{} done", clock());
}
