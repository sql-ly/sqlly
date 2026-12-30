//! Masked Copy against real servers. Ignored by default; each test needs its
//! own variable, `host:port:user`, and the password in
//! `SQLLY_MASKED_COPY_PASSWORD`:
//!
//! `SQLLY_MASKED_COPY_MSSQL`, `SQLLY_MASKED_COPY_PG`, `SQLLY_MASKED_COPY_MYSQL`,
//! and `SQLLY_MASKED_COPY_MARIADB` with `SQLLY_MASKED_COPY_MARIADB_PASSWORD`
//!
//! It creates and drops databases whose names start with `masked_copies_`.

use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef, StudioError,
};
use sqlly_services::masked_copy::session::Session;
use sqlly_services::masked_copy::{
    ColumnRule, CopyCancel, CopyEngine, CopyEvent, CopyOutcome, CopyPlan, CopyRequest, CopyTarget,
    MaskKey, MaskKind, RowMode, Severity, TableId, count_rows, inspect, load_schema, parts,
    preview, run_copy, suggest::new_plan,
};
use sqlly_services::{DefaultMetadataService, QueryEvent, QueryExecutor, QueryHandle, Services};
use tokio::sync::mpsc::unbounded_channel;

struct Server {
    kind: DatabaseType,
    variable: &'static str,
    home: &'static str,
    /// Prefix of the tables that live in a second schema.
    schema: &'static str,
    setup: &'static [&'static str],
    /// Code that names the source database (`{source}`), so running it from
    /// the copy would change the source.
    reaching: &'static [&'static str],
    /// Every view, trigger, routine and event of a database, one text each.
    code: &'static str,
    /// Runs the copied routine; `None` where a database cannot reach another.
    call: Option<&'static str>,
    /// Values of every type, written as one text per row.
    types: &'static str,
}

const MSSQL: Server = Server {
    kind: DatabaseType::SqlServer,
    variable: "SQLLY_MASKED_COPY_MSSQL",
    home: "master",
    schema: "sales.",
    setup: &[
        "CREATE SCHEMA sales",
        "CREATE TABLE sales.customers (id int IDENTITY(1,1) PRIMARY KEY, full_name nvarchar(80) NOT NULL, email nvarchar(120) NOT NULL UNIQUE, birth_date date NULL, referred_by int NULL REFERENCES sales.customers(id), favourite_order int NULL, name_length AS LEN(full_name))",
        "CREATE TABLE sales.orders (id int IDENTITY(1,1) PRIMARY KEY, customer_id int NOT NULL REFERENCES sales.customers(id), total decimal(12,2) NOT NULL CHECK (total >= 0))",
        "ALTER TABLE sales.customers ADD CONSTRAINT fk_favourite FOREIGN KEY (favourite_order) REFERENCES sales.orders(id)",
        "CREATE TYPE sales.word FROM nvarchar(50) NOT NULL",
        "CREATE SEQUENCE sales.ticket AS int START WITH 5",
        "CREATE TABLE sales.audit (id int IDENTITY(1,1) PRIMARY KEY, what sales.word, ticket int NOT NULL DEFAULT (NEXT VALUE FOR sales.ticket))",
        "CREATE TRIGGER sales.on_order ON sales.orders AFTER INSERT AS INSERT INTO sales.audit (what) SELECT 'fired' FROM inserted",
        "CREATE VIEW sales.big_orders AS SELECT * FROM sales.orders WHERE total > 100",
        "CREATE TABLE sales.kinds (id int PRIMARY KEY, a bigint, b decimal(20,6), c float, d datetime2(7), e datetimeoffset(3), f uniqueidentifier, g varbinary(20), h bit, i nvarchar(max), j time(3), k money, l varchar(20), m datetime)",
        "INSERT INTO sales.kinds VALUES (1, 9007199254740993, 12345678901234.123456, 0.1, '2026-01-02T03:04:05.1234567', '2026-01-02T03:04:05.123+02:00', '6F9619FF-8B86-D011-B42D-00C04FC964FF', 0x00FF10, 1, N'Zoë ''q'' \\ 漢字' + NCHAR(10) + 'x', '23:59:59.997', 12.3456, 'plain', '2026-01-02T03:04:05.997'), (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, N'', NULL, NULL, NULL, NULL)",
    ],
    reaching: &[
        "CREATE PROCEDURE sales.note AS INSERT INTO {source}.sales.audit (what) VALUES ('routine')",
        "CREATE PROCEDURE sales.hidden AS EXEC('DELETE FROM {source}.sales.audit')",
        "CREATE VIEW sales.audited AS SELECT id FROM {source}.sales.audit",
        "CREATE TRIGGER sales.on_audit ON sales.orders AFTER INSERT AS INSERT INTO {source}.sales.audit (what) SELECT 'also' FROM inserted",
    ],
    code: "SELECT CONCAT(o.type COLLATE DATABASE_DEFAULT, ' ', o.name, ' ', CONVERT(varchar(30), o.modify_date, 126), ' ', m.definition) FROM sys.objects o JOIN sys.sql_modules m ON m.object_id = o.object_id ORDER BY o.name",
    call: Some("EXEC sales.note"),
    types: "SELECT CONCAT_WS('|', id, a, b, CONVERT(varchar(40), c, 3), CONVERT(varchar(40), d, 126), CONVERT(varchar(40), e, 126), f, CONVERT(varchar(50), g, 1), h, i, j, CONVERT(varchar(40), k, 2), l, CONVERT(varchar(40), m, 126), CASE WHEN i IS NULL THEN 'null' ELSE 'set' END) FROM sales.kinds ORDER BY id",
};

const PG: Server = Server {
    kind: DatabaseType::Postgres,
    variable: "SQLLY_MASKED_COPY_PG",
    home: "postgres",
    schema: "sales.",
    setup: &[
        "CREATE SCHEMA sales",
        "CREATE TABLE sales.customers (id serial PRIMARY KEY, full_name text NOT NULL, email varchar(120) NOT NULL UNIQUE, birth_date date, referred_by int REFERENCES sales.customers(id), favourite_order int, name_length int GENERATED ALWAYS AS (length(full_name)) STORED)",
        "CREATE TABLE sales.orders (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, customer_id int NOT NULL REFERENCES sales.customers(id), total numeric(12,2) NOT NULL CHECK (total >= 0))",
        "ALTER TABLE sales.customers ADD CONSTRAINT fk_favourite FOREIGN KEY (favourite_order) REFERENCES sales.orders(id)",
        "CREATE TABLE sales.audit (id serial PRIMARY KEY, what text)",
        "CREATE FUNCTION sales.log_order() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO sales.audit (what) VALUES ('fired'); RETURN NEW; END $$",
        "CREATE TRIGGER on_order AFTER INSERT ON sales.orders FOR EACH ROW EXECUTE FUNCTION sales.log_order()",
        "CREATE VIEW sales.big_orders AS SELECT * FROM sales.orders WHERE total > 100",
        "CREATE TYPE sales.mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE sales.kinds (id int PRIMARY KEY, a bigint, b numeric(20,6), c double precision, d timestamp, e timestamptz, f uuid, g bytea, h boolean, i text, j time, k jsonb, l int[], m interval, n sales.mood, o inet)",
        "INSERT INTO sales.kinds VALUES (1, 9007199254740993, 12345678901234.123456, 0.1, '2026-01-02 03:04:05.123456', '2026-01-02 03:04:05.123+02', '6f9619ff-8b86-d011-b42d-00c04fc964ff', '\\x00ff10', true, E'Zoë ''q'' \\\\ 漢字\\nx', '23:59:59.997', '{\"a\": [1, null]}', '{1,2}', '1 day 02:03', 'ok', '10.0.0.1'), (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, '', NULL, NULL, NULL, NULL, NULL, NULL)",
    ],
    reaching: &[],
    code: "SELECT pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = 'sales' UNION ALL SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE NOT tgisinternal UNION ALL SELECT definition FROM pg_views WHERE schemaname = 'sales' ORDER BY 1",
    call: None,
    types: "SELECT kinds::text FROM sales.kinds ORDER BY id",
};

const MYSQL: Server = Server {
    kind: DatabaseType::MySql,
    variable: "SQLLY_MASKED_COPY_MYSQL",
    home: "mysql",
    schema: "",
    setup: &[
        "CREATE TABLE customers (id int AUTO_INCREMENT PRIMARY KEY, full_name varchar(80) NOT NULL, email varchar(120) NOT NULL UNIQUE, birth_date date, referred_by int, favourite_order int, name_length int GENERATED ALWAYS AS (char_length(full_name)) STORED, FOREIGN KEY (referred_by) REFERENCES customers(id))",
        "CREATE TABLE orders (id int AUTO_INCREMENT PRIMARY KEY, customer_id int NOT NULL, total decimal(12,2) NOT NULL CHECK (total >= 0), FOREIGN KEY (customer_id) REFERENCES customers(id))",
        "ALTER TABLE customers ADD CONSTRAINT fk_favourite FOREIGN KEY (favourite_order) REFERENCES orders(id)",
        "CREATE TABLE audit (id int AUTO_INCREMENT PRIMARY KEY, what varchar(50))",
        "CREATE TRIGGER on_order AFTER INSERT ON orders FOR EACH ROW INSERT INTO audit (what) VALUES ('fired')",
        "CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 100",
        "CREATE TABLE kinds (id int PRIMARY KEY, a bigint unsigned, b decimal(20,6), c double, d datetime(6), e timestamp(3) NULL, f enum('sad','ok'), g varbinary(20), h bit(5), i longtext, j time(3), k json, l set('x','y'), m year)",
        "INSERT INTO kinds VALUES (1, 18446744073709551615, 12345678901234.123456, 0.1, '2026-01-02 03:04:05.123456', '2026-01-02 03:04:05.123', 'ok', x'00FF10', b'10101', 'Zoë ''q'' \\\\ 漢字\\nx', '-23:59:59.997', '{\"a\": [1, null]}', 'x,y', 2026), (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, '', NULL, NULL, NULL, NULL)",
    ],
    reaching: &[
        "CREATE PROCEDURE note() INSERT INTO {source}.audit (what) VALUES ('routine')",
        "CREATE PROCEDURE hidden() BEGIN SET @q = 'DELETE FROM {source}.audit'; PREPARE q FROM @q; EXECUTE q; END",
        "CREATE VIEW audited AS SELECT id FROM {source}.audit",
        "CREATE TRIGGER on_audit AFTER INSERT ON orders FOR EACH ROW INSERT INTO {source}.audit (what) VALUES ('also')",
        "CREATE EVENT nightly ON SCHEDULE EVERY 1 DAY STARTS '2099-01-01' DO DELETE FROM {source}.audit",
    ],
    code: "SELECT * FROM (SELECT CONVERT(CONCAT('view ', table_name, ' ', view_definition) USING utf8mb4) AS code FROM information_schema.views WHERE table_schema = DATABASE() UNION ALL SELECT CONVERT(CONCAT('trigger ', trigger_name, ' ', created, ' ', action_statement) USING utf8mb4) FROM information_schema.triggers WHERE trigger_schema = DATABASE() UNION ALL SELECT CONVERT(CONCAT('routine ', routine_name, ' ', last_altered, ' ', routine_definition) USING utf8mb4) FROM information_schema.routines WHERE routine_schema = DATABASE() UNION ALL SELECT CONVERT(CONCAT('event ', event_name, ' ', last_altered, ' ', event_definition) USING utf8mb4) FROM information_schema.events WHERE event_schema = DATABASE()) all_code ORDER BY code",
    call: Some("CALL note()"),
    types: "SELECT CONCAT_WS('|', id, a, b, c, d, e, f, HEX(g), HEX(h), i, j, k, l, m, i IS NULL) FROM kinds ORDER BY id",
};

const MARIADB: Server = Server {
    kind: DatabaseType::MariaDb,
    variable: "SQLLY_MASKED_COPY_MARIADB",
    ..MYSQL
};

fn profile(server: &Server, database: &str) -> ConnectionProfile {
    let address = std::env::var(server.variable)
        .unwrap_or_else(|_| panic!("set {} to host:port:user", server.variable));
    let [host, port, user] = address.split(':').collect::<Vec<_>>()[..] else {
        panic!("{} is not host:port:user", server.variable);
    };
    let mut profile = ConnectionProfile::sql_login(
        "masked copy live test",
        host,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: if server.kind == DatabaseType::MariaDb {
                "SQLLY_MASKED_COPY_MARIADB_PASSWORD".into()
            } else {
                "SQLLY_MASKED_COPY_PASSWORD".into()
            },
        },
    );
    profile.port = port.parse().expect("port");
    profile.database_type = server.kind;
    profile.database = Some(database.to_string());
    profile.trust_server_certificate = true;
    if server.kind == DatabaseType::Postgres {
        profile.encrypt = false;
    }
    profile
}

async fn rebuild(server: &Server, names: &[&str], create: bool) {
    let mut home = Session::open(&profile(server, server.home))
        .await
        .expect("home");
    for name in names {
        assert!(name.starts_with("masked_copies_"));
        if server.kind == DatabaseType::SqlServer {
            home.execute(&format!(
                "IF DB_ID('{name}') IS NOT NULL ALTER DATABASE {name} SET SINGLE_USER WITH ROLLBACK IMMEDIATE"
            ))
            .await
            .expect("disconnect");
        }
        let force = if server.kind == DatabaseType::Postgres {
            " WITH (FORCE)"
        } else {
            ""
        };
        home.execute(&format!("DROP DATABASE IF EXISTS {name}{force}"))
            .await
            .expect("drop");
        if create {
            home.execute(&format!("CREATE DATABASE {name}"))
                .await
                .expect("create");
        }
    }
}

async fn texts(session: &mut Session, sql: &str) -> Vec<String> {
    session
        .query(sql)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .iter()
        .map(|row| match row.first() {
            Some(CellValue::String(text)) => text.clone(),
            // As MariaDB 10.11 sends numbers put together.
            Some(CellValue::Bytes(bytes)) => String::from_utf8(bytes.to_vec()).expect("text"),
            other => panic!("not text: {other:?}"),
        })
        .collect()
}

async fn round_trip(server: Server) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    let (from, to, replay) = (
        format!("masked_copies_{tag}_src"),
        format!("masked_copies_{tag}_dst"),
        format!("masked_copies_{tag}_sql"),
    );
    rebuild(&server, &[&from, &to, &replay], true).await;
    let source = profile(&server, &from);
    let s = server.schema;
    let mut db = Session::open(&source).await.expect("source");
    for sql in server.setup {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    for sql in server.reaching {
        let sql = sql.replace("{source}", &from);
        db.execute(&sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    for id in 1..=40 {
        let referred = if id > 1 {
            (id / 2).to_string()
        } else {
            "NULL".into()
        };
        db.execute(&format!(
            "INSERT INTO {s}customers (full_name, email, birth_date, referred_by) VALUES ('Realname{id} Realfamily{id}', 'person{id}@realcompany.test', '1980-02-03', {referred})"
        ))
        .await
        .expect("customer");
        for total in [10, 250] {
            db.execute(&format!(
                "INSERT INTO {s}orders (customer_id, total) VALUES ({id}, {total})"
            ))
            .await
            .expect("order");
        }
    }
    db.execute(&format!("UPDATE {s}customers SET favourite_order = id * 2"))
        .await
        .expect("favourite");

    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let table = |name: &str| {
        inspection
            .schema
            .tables
            .keys()
            .map(ToString::to_string)
            .find(|table| table == name || table.ends_with(&format!(".{name}")))
            .unwrap_or_else(|| panic!("no table {name}"))
    };
    let customers = plan.tables.get_mut(&table("customers")).expect("customers");
    customers.rows = RowMode::Start;
    customers.condition = Some("id IN (20, 21)".into());
    customers
        .columns
        .insert("id".into(), ColumnRule::new(MaskKind::Format));
    plan.tables.get_mut(&table("audit")).expect("audit").rows = RowMode::None;
    let kinds = plan.tables.get_mut(&table("kinds")).expect("kinds");
    kinds.rows = RowMode::All;
    for rule in kinds.columns.values_mut() {
        *rule = ColumnRule::new(MaskKind::Keep);
    }

    let script = tempfile::tempdir().expect("folder");
    let file = script.path().join("copy.sql");
    let audit = format!("SELECT count(*) FROM {s}audit");
    let code_before = texts(&mut db, server.code).await;
    let audit_before = db.count(&audit).await.expect("audit");
    assert!(code_before.len() >= server.reaching.len());
    let mut request = CopyRequest {
        source,
        plan,
        key: MaskKey::new("live test secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(profile(&server, &to)),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("copy");
    assert!(outcome.kept, "{:?}", outcome.leaks);
    let skipped: Vec<_> = outcome
        .warnings
        .iter()
        .filter(|warning| warning.key() == Some("services.masked_copy.warnings.object_skipped"))
        .collect();
    assert!(skipped.is_empty(), "{skipped:?}");
    let left: Vec<_> = outcome
        .warnings
        .iter()
        .filter(|warning| warning.fallback().contains("was left out"))
        .collect();
    assert!(
        left.iter()
            .all(|warning| warning.key() == Some("services.masked_copy.warnings.names_source")),
        "{left:?}"
    );
    assert!(outcome.leaks.originals > 0);

    let mut copy = Session::open(&profile(&server, &to)).await.expect("copy");
    assert_eq!(db.shares_database(&mut copy).await, Some(false));
    let mut twin = Session::open(&profile(&server, &from)).await.expect("twin");
    assert_eq!(db.shares_database(&mut twin).await, Some(true));
    // The locks are gone again.
    assert_eq!(db.shares_database(&mut copy).await, Some(false));
    drop(twin);
    // The source under another name, with permission to delete: still refused.
    let mut disguised = profile(&server, &from);
    disguised.server = if disguised.server == "localhost" {
        "127.0.0.1".into()
    } else {
        "localhost".into()
    };
    let onto_itself = CopyRequest {
        source: request.source.clone(),
        plan: request.plan.clone(),
        key: request.key.clone(),
        target: CopyTarget::Database {
            profile: Box::new(disguised),
            production: false,
        },
        create_structure: false,
        replace_rows: true,
        undo_on_leak: true,
    };
    let refused = run_copy(
        &Services::new(),
        &onto_itself,
        &CopyCancel::default(),
        &events,
    )
    .await
    .expect_err("the source itself");
    assert!(refused.to_string().contains("same database"), "{refused}");
    let emails_sql = format!("SELECT email FROM {s}customers ORDER BY email");
    let emails = texts(&mut copy, &emails_sql).await;
    // 20 and 21, and the chain that referred them: 10, 5, 2, 1.
    assert_eq!(emails.len(), 6);
    assert!(
        emails.iter().all(|email| email.ends_with("@example.com")),
        "{emails:?}"
    );
    let count = async |copy: &mut Session, sql: String| copy.count(&sql).await.expect("count");
    assert_eq!(
        count(&mut copy, format!("SELECT count(*) FROM {s}orders")).await,
        2 * 2 + 4
    );
    assert_eq!(
        count(&mut copy, format!("SELECT count(*) FROM {s}audit")).await,
        0
    );
    assert!(count(&mut copy, format!("SELECT count(*) FROM {s}big_orders")).await > 0);
    assert_eq!(
        texts(&mut copy, server.types).await,
        texts(&mut db, server.types).await
    );

    // Code whose text names the source is reported, not copied, and events
    // are never copied.
    let named: Vec<_> = outcome
        .warnings
        .iter()
        .filter(|warning| warning.key() == Some("services.masked_copy.warnings.names_source"))
        .collect();
    assert_eq!(named.len(), usize::from(server.call.is_some()), "{named:?}");
    let copied = texts(&mut copy, server.code)
        .await
        .join("\n")
        .to_lowercase();
    assert!(!copied.contains(&from), "{copied}");
    assert!(!copied.contains("hidden") && !copied.contains("event nightly"));

    // The copy behaves like a database: keys go on, triggers fire.
    copy.execute(&format!(
        "INSERT INTO {s}orders (customer_id, total) SELECT MIN(id), 5 FROM {s}customers"
    ))
    .await
    .expect("next order");
    let mut expected = 1;
    if let Some(call) = server.call {
        // The copied routine and the second trigger write to the copy.
        copy.execute(call).await.expect("routine");
        expected = 3;
    }
    assert_eq!(count(&mut copy, audit.clone()).await, expected);
    drop(db);
    let mut db = Session::open(&profile(&server, &from))
        .await
        .expect("source again");
    assert_eq!(count(&mut db, audit).await, audit_before);
    assert_eq!(texts(&mut db, server.code).await, code_before);

    // The target now has rows, and is refused.
    request.create_structure = false;
    let refused = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect_err("rows");
    assert!(
        refused.to_string().contains("already has rows") || refused.to_string().contains("trigger"),
        "{refused}"
    );

    // The same copy as a script. SQLLY_MASKED_COPY_KEEP_SCRIPT keeps it, to
    // replay with the server's own command-line tool.
    request.create_structure = true;
    request.target = CopyTarget::Script {
        path: file.clone(),
        overwrite: false,
    };
    run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("script");
    if let Ok(keep) = std::env::var("SQLLY_MASKED_COPY_KEEP_SCRIPT") {
        std::fs::copy(
            &file,
            std::path::Path::new(&keep).join(format!("{tag}.sql")),
        )
        .expect("keep");
    }
    drop(copy);
    drop(db);
    if std::env::var_os("SQLLY_MASKED_COPY_KEEP").is_none() {
        rebuild(&server, &[&from, &to, &replay], false).await;
    }
}

/// What an independent review found, on the server it applies to.
struct Review {
    setup: &'static [&'static str],
    rules: &'static [(&'static str, &'static str, MaskKind)],
    /// Texts that must not be in the copy, one column per query.
    masked: &'static [&'static str],
    /// Queries whose answers are the same in the source and the copy.
    same: &'static [&'static str],
    /// Parts of warnings the result has to give.
    says: &'static [&'static str],
    /// Not in the copy's code or comments.
    absent: &'static str,
}

async fn review(server: Server, case: Review) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    let (from, to) = (
        format!("masked_copies_{tag}_rsrc"),
        format!("masked_copies_{tag}_rdst"),
    );
    rebuild(&server, &[&from, &to], true).await;
    let source = profile(&server, &from);
    let mut db = Session::open(&source).await.expect("source");
    for sql in case.setup {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    for table in plan.tables.values_mut() {
        table.rows = RowMode::All;
        // Whatever is undecided is not what this test is about.
        for rule in table.columns.values_mut() {
            if rule.mask == MaskKind::Undecided {
                *rule = ColumnRule::new(MaskKind::Keep);
            }
        }
    }
    for (table, column, kind) in case.rules {
        let planned = plan
            .tables
            .iter_mut()
            .find(|(name, _)| *name == table || name.ends_with(&format!(".{table}")))
            .unwrap_or_else(|| panic!("no table {table}"))
            .1;
        if column.is_empty() {
            planned.rows = RowMode::None;
        } else {
            planned
                .columns
                .insert((*column).into(), ColumnRule::new(*kind));
        }
    }
    let mut request = CopyRequest {
        source,
        plan,
        key: MaskKey::new("live review secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(profile(&server, &to)),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    for replace in [false, true] {
        request.create_structure = !replace;
        request.replace_rows = replace;
        let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
            .await
            .unwrap_or_else(|error| panic!("replace {replace}: {error}"));
        assert!(outcome.kept, "{:?}", outcome.leaks);
        let said: Vec<&str> = outcome
            .warnings
            .iter()
            .chain(&outcome.points)
            .map(|w| w.fallback())
            .collect();
        let said = said.join("\n");
        assert!(!said.contains("were deleted from the source"), "{said}");
        if !replace {
            for part in case.says {
                assert!(said.contains(part), "{part}: {said}");
            }
        }
        let mut copy = Session::open(&profile(&server, &to)).await.expect("copy");
        for sql in case.masked {
            let found = texts(&mut copy, sql).await;
            assert!(!found.is_empty(), "{sql}");
            let found = found.join("\n").to_lowercase();
            for piece in ["quintovic", "mariazel", "867530"] {
                assert!(!found.contains(piece), "{sql}: {found}");
            }
        }
        for sql in case.same {
            assert_eq!(
                texts(&mut copy, sql).await,
                texts(&mut db, sql).await,
                "{sql}"
            );
        }
        assert_eq!(copy.count(case.absent).await.expect(case.absent), 0);
    }
    drop(db);
    if std::env::var_os("SQLLY_MASKED_COPY_KEEP").is_none() {
        rebuild(&server, &[&from, &to], false).await;
    } else {
        request.create_structure = true;
        request.replace_rows = false;
        if let Ok(keep) = std::env::var("SQLLY_MASKED_COPY_KEEP_SCRIPT") {
            request.target = CopyTarget::Script {
                path: std::path::Path::new(&keep).join(format!("{tag}-review.sql")),
                overwrite: true,
            };
            run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
                .await
                .expect("script");
        }
    }
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_review() {
    review(MSSQL, Review {
        setup: &[
            "CREATE TABLE people (id int PRIMARY KEY, email nvarchar(80) COLLATE Latin1_General_CS_AS NOT NULL UNIQUE, phone decimal(12,0), reach float, contact varchar(60), api_ref char(32))",
            "INSERT INTO people VALUES (1, 'Mz@quintovic.org', 2128675301, 2128675301, 'Mariazel 212-867-5301', '6f9619ff8b86d011b42d00cf4fc964ff'), (2, 'mz@quintovic.org', 2128675302, 2128675302, '212-867-5302', '7f9619ff8b86d011b42d00cf4fc964ff')",
            "CREATE TABLE seats (tenant int, login nvarchar(40), PRIMARY KEY (tenant, login))",
            "INSERT INTO seats VALUES (1, 'Mz'), (2, 'mz')",
            "CREATE TABLE notes (id int PRIMARY KEY, body text, nbody ntext, doc xml)",
            "INSERT INTO notes VALUES (1, 'A long note with an address, mz@quintovic.org, and more', N'A long note with an address, mz@quintovic.org, and more', '<Quintovic mail=\"mz@quintovic.org\"/>')",
            // Values that sqlcmd would take for commands, and a view that uses a later one.
            "CREATE TABLE lines (id int PRIMARY KEY, line nvarchar(200))",
            "INSERT INTO lines VALUES (1, N'one' + NCHAR(10) + N'GO' + NCHAR(10) + N'DROP TABLE people'), (2, N'it''s' + NCHAR(13) + NCHAR(10) + N'  go 3' + NCHAR(13) + NCHAR(10) + N'x'), (3, N'a' + NCHAR(10) + N':r other.sql' + NCHAR(10) + N'!!dir' + NCHAR(10) + N'EXIT'), (4, N'costs $(PATH) or $5'), (5, N'漢字' + NCHAR(57344) + NCHAR(10) + N'quit')",
            "CREATE VIEW z_last AS SELECT id FROM lines",
            "CREATE VIEW a_first AS SELECT id FROM z_last",
            "CREATE VIEW far AS SELECT name FROM msdb.dbo.sysjobs",
            "CREATE VIEW b_uses_far AS SELECT name FROM dbo.far",
            "CREATE PROCEDURE keyed AS SELECT 'x' WHERE 'a' = 'password=hunter2222'",
            "CREATE PROCEDURE mailed AS SELECT 'boss@corp.test' AS address",
        ],
        rules: &[
            ("people", "phone", MaskKind::Format),
            ("people", "reach", MaskKind::Format),
            ("people", "contact", MaskKind::Phone),
            ("people", "api_ref", MaskKind::Format),
            ("seats", "login", MaskKind::FullName),
            ("notes", "body", MaskKind::Redact),
            ("notes", "nbody", MaskKind::Redact),
            ("notes", "doc", MaskKind::Filler),
            ("lines", "line", MaskKind::Keep),
        ],
        masked: &[
            "SELECT email FROM people",
            "SELECT CONVERT(varchar(20), phone) FROM people",
            "SELECT CONVERT(varchar(20), CONVERT(bigint, reach)) FROM people",
            "SELECT contact FROM people",
            "SELECT CONVERT(nvarchar(max), doc) FROM notes",
            "SELECT CONVERT(varchar(max), body) FROM notes",
        ],
        same: &[
            "SELECT CONVERT(varchar(9), LEN(RTRIM(api_ref))) FROM people",
            "SELECT RIGHT(CONVERT(varchar(max), body), 10) FROM notes",
            "SELECT RIGHT(CONVERT(nvarchar(max), nbody), 10) FROM notes",
            "SELECT CONVERT(varchar(9), COUNT(DISTINCT email)) FROM people",
            "SELECT line FROM lines ORDER BY id",
            "SELECT CONVERT(varchar(9), COUNT(*)) FROM a_first",
        ],
        says: &["far", "b_uses_far", "keyed", "mailed", "notes.body"],
        absent: "SELECT COUNT(*) FROM sys.sql_modules WHERE definition LIKE '%msdb%' OR definition LIKE '%hunter%'",
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_review() {
    review(PG, Review {
        setup: &[
            "CREATE TABLE people (id int PRIMARY KEY, email text NOT NULL UNIQUE, phone numeric(12,0), emails text[], prefs jsonb)",
            "INSERT INTO people VALUES (1, 'Mz@quintovic.org', 2128675301, '{mz@quintovic.org}', '{\"mz@quintovic.org\": {\"theme\": \"dark\"}}'), (2, 'mz@quintovic.org', 2128675302, NULL, '{\"Mariazel Quintovic\": 1}')",
            "COMMENT ON TABLE people IS 'ask Mariazel Quintovic'",
            "CREATE TABLE a_parent (id int PRIMARY KEY)",
            "CREATE TABLE b_child (id int PRIMARY KEY, up int REFERENCES b_child(id) ON DELETE RESTRICT, parent_id int NOT NULL REFERENCES a_parent(id) ON DELETE RESTRICT)",
            "INSERT INTO a_parent VALUES (1), (2)",
            "INSERT INTO b_child VALUES (1, NULL, 1), (2, 1, 2)",
            "CREATE TABLE lines (id int PRIMARY KEY, line text)",
            r"INSERT INTO lines VALUES (1, E'one\n\\q\n\\! touch /tmp/no\n\\.\nx'), (2, E'it''s\r\nGO\r\n:id $$ $sqlly$'), (3, E'a;\nCOMMIT;\nDROP TABLE people;')",
            // An index on a plain column beside an expression.
            "CREATE TABLE mixed (code text, email text)",
            "CREATE UNIQUE INDEX mixed_once ON mixed (code, lower(email))",
            "INSERT INTO mixed VALUES ('ab', 'x'), ('AB', 'x')",
            "CREATE VIEW a_first AS SELECT * FROM lines",
            "CREATE TABLE base (id int, note text)",
            "CREATE TABLE derived (extra int) INHERITS (base)",
            "INSERT INTO derived VALUES (1, 'x', 2)",
            "CREATE FUNCTION far() RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN (SELECT x FROM dblink('host=live', 'SELECT 1') AS t(x text)); END $$",
        ],
        rules: &[
            ("people", "phone", MaskKind::Format),
            ("people", "emails", MaskKind::Null),
            ("people", "prefs", MaskKind::Json),
            ("base", "", MaskKind::Keep),
            ("lines", "line", MaskKind::Keep),
            ("mixed", "code", MaskKind::Keep),
            ("derived", "note", MaskKind::Keep),
        ],
        masked: &[
            "SELECT email FROM people",
            "SELECT phone::text FROM people",
            "SELECT prefs::text FROM people",
        ],
        same: &[
            "SELECT count(DISTINCT email)::text FROM people",
            "SELECT derived::text FROM derived",
            "SELECT line FROM lines ORDER BY id",
            "SELECT count(*)::text FROM a_first",
            "SELECT b_child::text FROM b_child ORDER BY id",
        ],
        says: &["far", "people.prefs"],
        absent: "SELECT count(*) FROM pg_proc WHERE prosrc LIKE '%dblink%'",
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_review() {
    review(MYSQL, Review {
        setup: &[
            "CREATE TABLE people (id int PRIMARY KEY, email varchar(80) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL UNIQUE COMMENT 'ask Mariazel, 212-867-5309', phone decimal(12,0), born date) COMMENT='by mz@quintovic.org'",
            "SET SESSION sql_mode = 'ALLOW_INVALID_DATES'",
            "INSERT INTO people VALUES (1, 'Mz@quintovic.org', 2128675301, '1984-02-31'), (2, 'mz@quintovic.org', 2128675302, '1984-00-00')",
            "CREATE TABLE rates (rate float PRIMARY KEY, name varchar(20))",
            "INSERT INTO rates VALUES (1.2345678, 'a'), (16777216.5, 'b'), (0.1, 'c')",
            "CREATE TABLE `lines` (id int PRIMARY KEY, line varchar(200) CHARACTER SET utf8mb4)",
            r"INSERT INTO `lines` VALUES (1, 'one\nDELIMITER $$\nx'), (2, 'it''s\r\n\\! touch /tmp/no\r\nGO'), (3, 'zero\0byte\Zend'), (4, 'a;\nCOMMIT;\nsource x'), (5, 'back\\nslash')",
            "CREATE VIEW a_first AS SELECT * FROM `lines`",
            "CREATE VIEW far AS SELECT User FROM mysql.user",
        ],
        rules: &[
            ("people", "phone", MaskKind::Format),
            ("people", "born", MaskKind::DateShift),
            ("lines", "line", MaskKind::Keep),
        ],
        masked: &[
            "SELECT email FROM people",
            "SELECT CAST(phone AS CHAR) FROM people",
        ],
        same: &[
            "SELECT CONCAT(name, ' ', CAST(rate + 0e0 AS CHAR)) FROM rates ORDER BY name",
            "SELECT CAST(COUNT(DISTINCT email) AS CHAR) FROM people",
            "SELECT HEX(line) FROM `lines` ORDER BY id",
            "SELECT CAST(COUNT(*) AS CHAR) FROM a_first",
        ],
        says: &["far"],
        absent: "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND (COLUMN_COMMENT <> '' OR CAST(COLUMN_DEFAULT AS CHAR) LIKE '1984%')",
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server() {
    round_trip(MSSQL).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres() {
    round_trip(PG).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql() {
    round_trip(MYSQL).await;
}

/// A connection that names no database lands in the login's own.
#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_without_a_database_in_the_profile() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (from, to) = ("masked_copies_own_src", "masked_copies_own_dst");
    const LOGIN: &str = "masked_copies_login";
    rebuild(&MSSQL, &[from, to], true).await;
    let mut home = Session::open(&profile(&MSSQL, MSSQL.home))
        .await
        .expect("home");
    let drop_login = format!("IF SUSER_ID('{LOGIN}') IS NOT NULL DROP LOGIN {LOGIN}");
    home.execute(&drop_login).await.expect("old login");
    let password = std::env::var("SQLLY_MASKED_COPY_PASSWORD").expect("password");
    home.execute(&format!(
        "CREATE LOGIN {LOGIN} WITH PASSWORD = '{}', DEFAULT_DATABASE = {from}",
        password.replace('\'', "''")
    ))
    .await
    .map_err(|_| "no login")
    .expect("login");
    home.execute(&format!(
        "ALTER AUTHORIZATION ON DATABASE::{from} TO {LOGIN}"
    ))
    .await
    .expect("owner");
    let mut db = Session::open(&profile(&MSSQL, from)).await.expect("source");
    db.execute("CREATE TABLE dbo.t (id int PRIMARY KEY)")
        .await
        .expect("table");
    db.execute(&format!(
        "CREATE PROCEDURE dbo.wipe AS EXEC('DELETE FROM {from}.dbo.t')"
    ))
    .await
    .expect("procedure");
    drop(db);
    let mut source = profile(&MSSQL, from);
    source.database = None;
    if let sqlly_core::AuthenticationType::SqlLogin { username, .. } = &mut source.authentication {
        *username = LOGIN.into();
    }
    let schema = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect")
        .schema;
    let mut plan = new_plan(&schema);
    for table in plan.tables.values_mut() {
        table.rows = RowMode::All;
        table
            .columns
            .insert("id".into(), ColumnRule::new(MaskKind::Keep));
    }
    let request = CopyRequest {
        source,
        plan,
        key: MaskKey::new("live review secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(profile(&MSSQL, to)),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("run");
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.fallback().contains("wipe")),
        "{:?}",
        outcome.warnings
    );
    let mut copy = Session::open(&profile(&MSSQL, to)).await.expect("copy");
    assert_eq!(
        copy.count("SELECT COUNT(*) FROM sys.sql_modules")
            .await
            .expect("modules"),
        0,
        "code that reaches the source"
    );
    drop(copy);
    rebuild(&MSSQL, &[from, to], false).await;
    home.execute(&drop_login).await.expect("login gone");
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_without_a_database_is_refused() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut source = profile(&MYSQL, MYSQL.home);
    source.database = None;
    let mut session = Session::open(&source).await.expect("connect");
    let refused = session.database().await.expect_err("no database");
    assert!(refused.to_string().contains("no database"), "{refused}");
}

/// Conditions and orders that call something, through every way SQLly runs one.
struct Calls {
    setup: &'static [&'static str],
    /// One text that changes when anything was written.
    state: &'static str,
    /// Refused before the source sees them.
    refused: &'static [&'static str],
    /// Calls a function of the database that writes: named in a warning, and
    /// stopped by the read-only transaction.
    writes: Option<(&'static str, &'static str)>,
    /// Calls one that only reads: named in a warning, and runs.
    reads: &'static str,
}

/// The errors of counting, previewing and copying with one condition.
async fn try_all(source: &ConnectionProfile, plan: &CopyPlan, table: &str) -> [Option<String>; 3] {
    let key = MaskKey::new("live test secret 123").expect("key");
    let (events, _keep) = unbounded_channel();
    let counted = count_rows(source, plan, &CopyCancel::default(), &events).await;
    let previewed = preview(source, plan, &key, table, 5).await;
    let folder = tempfile::tempdir().expect("folder");
    let request = CopyRequest {
        source: source.clone(),
        plan: plan.clone(),
        key,
        target: CopyTarget::Script {
            path: folder.path().join("copy.sql"),
            overwrite: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let copied = run_copy(&Services::new(), &request, &CopyCancel::default(), &events).await;
    [
        counted.err().map(|error| error.to_string()),
        previewed.err().map(|error| error.to_string()),
        copied.err().map(|error| error.to_string()),
    ]
}

async fn calls(server: Server, calls: Calls) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let from = format!("masked_copies_{:?}_calls", server.kind).to_lowercase();
    rebuild(&server, &[&from], true).await;
    let source = profile(&server, &from);
    let mut db = Session::open(&source).await.expect("source");
    for sql in calls.setup {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    // A second session, for the functions that end one.
    let mut other = Session::open(&source).await.expect("other session");
    let pid = if server.kind == DatabaseType::Postgres {
        texts(&mut other, "SELECT pg_backend_pid()::text").await[0].clone()
    } else {
        String::new()
    };
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let table = plan
        .tables
        .keys()
        .find(|name| name.ends_with("people"))
        .expect("people")
        .clone();
    for (name, other) in &mut plan.tables {
        other.rows = if *name == table {
            RowMode::Start
        } else {
            RowMode::None
        };
        for rule in other.columns.values_mut() {
            *rule = ColumnRule::new(MaskKind::Keep);
        }
    }
    let before = texts(&mut db, calls.state).await;
    let with = |text: &str, order: bool| {
        let mut plan = plan.clone();
        let people = plan.tables.get_mut(&table).expect("people");
        let text = Some(text.replace("{pid}", &pid));
        if order {
            people.order = text;
        } else {
            people.condition = text;
        }
        plan
    };
    let mut passed = Vec::new();
    for text in calls.refused {
        for order in [false, true] {
            let plan = with(text, order);
            let named = plan.check(&inspection.schema, None).iter().any(|problem| {
                problem.severity == Severity::Block
                    && matches!(
                        problem.message.key(),
                        Some(
                            "services.masked_copy.problems.condition_locks"
                                | "services.masked_copy.problems.condition_writes"
                                | "services.masked_copy.problems.condition_invalid"
                        )
                    )
            });
            let errors = try_all(&source, &plan, &table).await;
            let refused = errors.iter().all(|error| {
                error
                    .as_ref()
                    .is_some_and(|error| error.contains("Problems to fix"))
            });
            if !named || !refused {
                passed.push((text, order, named, errors));
            }
            assert_eq!(texts(&mut db, calls.state).await, before, "{text}");
            assert_eq!(other.count("SELECT 1").await.expect("alive"), 1, "{text}");
        }
    }
    assert!(passed.is_empty(), "not refused by name: {passed:#?}");

    let warned = |plan: &CopyPlan, name: &str| {
        plan.check(&inspection.schema, None).iter().any(|problem| {
            problem.message.key() == Some("services.masked_copy.problems.condition_function")
                && problem.message.fallback().contains(name)
        })
    };
    if let Some((text, name)) = calls.writes {
        let plan = with(text, false);
        assert!(warned(&plan, name), "{text}");
        for error in try_all(&source, &plan, &table).await {
            let error = error.unwrap_or_else(|| panic!("{text} ran")).to_lowercase();
            assert!(
                // PostgreSQL's and MySQL's "read-only transaction".
                error.contains("25006") || error.contains("1792"),
                "{text}: {error}"
            );
        }
        assert_eq!(texts(&mut db, calls.state).await, before, "{text}");
    }
    let plan = with(calls.reads, false);
    assert!(warned(&plan, "reads"));
    assert_eq!(try_all(&source, &plan, &table).await, [None, None, None]);
    let (events, _keep) = unbounded_channel();
    let counted = count_rows(&source, &plan, &CopyCancel::default(), &events)
        .await
        .expect("count");
    assert!(
        counted.warnings.iter().any(|warning| {
            warning.key() == Some("services.masked_copy.problems.condition_function")
        }),
        "{:?}",
        counted.warnings
    );
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_conditions_only_read() {
    calls(PG, Calls {
        setup: &[
            "CREATE EXTENSION dblink",
            "CREATE TABLE people (id int PRIMARY KEY, n int)",
            "INSERT INTO people VALUES (1, 1), (2, 2)",
            "CREATE TABLE audit (id int)",
            "CREATE SEQUENCE ids",
            "SELECT lo_from_bytea(424242, 'before')",
            "CREATE FUNCTION writes(n int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit VALUES (n); RETURN n; END $$",
            "CREATE FUNCTION reads(n int) RETURNS int LANGUAGE sql AS 'SELECT n'",
            "CREATE FUNCTION elsewhere(n int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN PERFORM dblink_exec('dbname=' || current_database() || ' user=postgres', 'INSERT INTO audit VALUES (7)'); RETURN n; END $$",
        ],
        state: "SELECT concat_ws('|', (SELECT count(*) FROM audit), (SELECT count(*) FROM people), (SELECT last_value || ' ' || is_called FROM ids), (SELECT count(*) FROM pg_largeobject_metadata), encode(lo_get(424242), 'escape'))",
        refused: &[
            "dblink_exec('dbname=masked_copies_postgres_calls user=postgres', 'INSERT INTO audit VALUES (1)') IS NOT NULL",
            "EXISTS (SELECT 1 FROM dblink('dbname=masked_copies_postgres_calls user=postgres', 'INSERT INTO audit VALUES (1) RETURNING id') AS d(id int))",
            "nextval('ids') > 0",
            "pg_catalog.nextval('ids') > 0",
            "\"nextval\"('ids') > 0",
            "NEXTVAL ('ids') > 0",
            "setval('ids', 99) > 0",
            "lo_creat(-1) > 0",
            "lo_create(0) > 0",
            "lo_from_bytea(0, 'x') > 0",
            "lo_put(424242, 0, 'after') IS NULL",
            "lo_unlink(424242) = 1",
            "lo_truncate(lo_open(424242, 131072), 0) = 0",
            "lowrite(lo_open(424242, 131072), 'after') > 0",
            "lo_import('/etc/hostname') > 0",
            "lo_export(424242, '/tmp/masked_copies_export') = 1",
            "pg_terminate_backend({pid})",
            "pg_cancel_backend({pid})",
            "set_config('transaction_read_only', 'off', false) = 'off'",
            "pg_reload_conf()",
            "query_to_xml('INSERT INTO audit VALUES (1) RETURNING id', true, true, '') IS NOT NULL",
        ],
        writes: Some(("writes(id) > 0", "writes")),
        reads: "public.reads(id) > 0",
    })
    .await;

    // What the transaction itself stops, without the check of names.
    let source = profile(&PG, "masked_copies_postgres_calls");
    let mut session = Session::open(&source).await.expect("session");
    for sql in [
        "SELECT nextval('ids')::text",
        "SELECT setval('ids', 99)::text",
        "SELECT writes(1)::text",
        "SELECT set_config('transaction_read_only', 'off', false)",
    ] {
        session.begin_reading().await.expect("begin");
        let _ = session.query("SELECT 1").await.expect("a snapshot");
        let error = session.query(sql).await.expect_err(sql).to_string();
        assert!(
            // "read-only transaction", "must be set before any query"
            error.contains("25006") || error.contains("25001"),
            "{sql}: {error}"
        );
        session.end_reading().await;
    }

    // The limit the warning and the docs describe: a function that writes over
    // a connection of its own is named, and not stopped.
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    plan.tables
        .get_mut("public.people")
        .expect("people")
        .condition = Some("elsewhere(id) > 0".into());
    assert!(plan.check(&inspection.schema, None).iter().any(|problem| {
        problem.message.key() == Some("services.masked_copy.problems.condition_function")
            && problem.message.fallback().contains("elsewhere")
    }));
    session.begin_reading().await.expect("begin");
    session
        .query("SELECT elsewhere(1)::text")
        .await
        .expect("not stopped");
    session.end_reading().await;
    let written = session.count("SELECT count(*) FROM audit").await;
    assert_eq!(written.expect("count"), 1);
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_conditions_only_read() {
    calls(MYSQL, Calls {
        setup: &[
            "CREATE TABLE people (id int PRIMARY KEY, n int)",
            "INSERT INTO people VALUES (1, 1), (2, 2)",
            "CREATE TABLE audit (id int)",
            "CREATE FUNCTION writes(n int) RETURNS int DETERMINISTIC MODIFIES SQL DATA BEGIN INSERT INTO audit VALUES (n); RETURN n; END",
            "CREATE FUNCTION `reads`(n int) RETURNS int DETERMINISTIC NO SQL RETURN n",
        ],
        state: "SELECT CONCAT_WS('|', (SELECT count(*) FROM audit), (SELECT count(*) FROM people), COALESCE(IS_USED_LOCK('masked_copies'), 'free'))",
        refused: &[
            "GET_LOCK('masked_copies', 1) = 1",
            "get_lock ('masked_copies', 1) = 1",
            "RELEASE_ALL_LOCKS() >= 0",
            "id IN (SELECT id FROM (SELECT id FROM people LOCK IN SHARE MODE) AS p)",
            "id IN (SELECT id FROM (SELECT id FROM people FOR SHARE) AS p)",
        ],
        writes: Some(("writes(id) > 0", "writes")),
        reads: "`reads`(id) > 0",
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_conditions_only_read() {
    calls(MSSQL, Calls {
        setup: &[
            "CREATE TABLE people (id int PRIMARY KEY, n int)",
            "INSERT INTO people VALUES (1, 1), (2, 2)",
            "CREATE TABLE audit (id int)",
            "CREATE SEQUENCE ids AS int START WITH 5",
            "CREATE FUNCTION dbo.reads(@n int) RETURNS int AS BEGIN RETURN @n END",
        ],
        state: "SELECT CONCAT_WS('|', (SELECT count(*) FROM audit), (SELECT count(*) FROM people), CONVERT(varchar(20), (SELECT current_value FROM sys.sequences WHERE name = 'ids')))",
        refused: &[
            "id < NEXT VALUE FOR dbo.ids",
            "id IN (SELECT id FROM OPENROWSET('MSOLEDBSQL', 'Server=.;Trusted_Connection=yes', 'INSERT INTO audit VALUES (1)'))",
            "id IN (SELECT id FROM OPENQUERY(other, 'INSERT INTO audit VALUES (1)'))",
            "id IN (SELECT id FROM people WITH (TABLOCKX))",
            "id IN (SELECT id FROM people AS p (XLOCK, HOLDLOCK))",
        ],
        writes: None,
        reads: "[dbo].[reads](id) > 0",
    })
    .await;
    // T-SQL functions cannot write at all, and a write in the reading
    // transaction is rolled back.
    let source = profile(&MSSQL, "masked_copies_sqlserver_calls");
    let mut session = Session::open(&source).await.expect("session");
    let refused = session
        .execute("CREATE FUNCTION dbo.writes(@n int) RETURNS int AS BEGIN INSERT INTO audit VALUES (@n); RETURN @n END")
        .await
        .expect_err("SQL Server refuses it");
    assert!(refused.to_string().contains("443"), "{refused}");
    session.begin_reading().await.expect("begin");
    session
        .execute("INSERT INTO audit VALUES (1)")
        .await
        .expect("no read-only mode");
    session.end_reading().await;
    let written = session.count("SELECT count(*) FROM audit").await;
    assert_eq!(written.expect("count"), 0);
}

/// Names no pattern or split may trip over. The schema and the table both hold
/// a dot, so `odd.one` + `my.people` must not become another pair.
const ODD_SCHEMA: &str = "odd.one";
const ODD_TABLES: [&str; 2] = ["my.people [x] \"q\" é", "their.orders"];
const ODD_COLUMNS: [&str; 7] = [
    "e.mail",
    "full name",
    "br[ack]et",
    "quo\"te",
    "it's `odd`",
    "Größe.名前",
    "a.b.c",
];

fn odd_secret(row: usize, at: usize) -> String {
    format!("Originalvalue{row}x{at}")
}

/// Columns with odd names are masked in a preview, a copy and a script, and a
/// mask for a column that is not there stops all of them.
async fn odd_names(source: ConnectionProfile, to: ConnectionProfile) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let kind = source.database_type;
    let engine = CopyEngine::for_database(kind).expect("engine");
    let quote = |name: &str| engine.quote(name);
    let schema = matches!(kind, DatabaseType::SqlServer | DatabaseType::Postgres);
    let place = |table: &str| {
        if schema {
            format!("{}.{}", quote(ODD_SCHEMA), quote(table))
        } else {
            quote(table)
        }
    };
    let mut db = Session::open(&source).await.expect("source");
    if schema {
        db.execute(&format!("CREATE SCHEMA {}", quote(ODD_SCHEMA)))
            .await
            .expect("schema");
    }
    let columns: Vec<String> = ODD_COLUMNS
        .iter()
        .map(|name| format!("{} varchar(60) NOT NULL", quote(name)))
        .collect();
    let [people, orders] = ODD_TABLES.map(place);
    let id = quote("row.id");
    let buyer = quote("buyer.id");
    for sql in [
        format!(
            "CREATE TABLE {people} ({id} int PRIMARY KEY, {})",
            columns.join(", ")
        ),
        format!(
            "CREATE TABLE {orders} ({id} int PRIMARY KEY, {buyer} int NOT NULL, FOREIGN KEY ({buyer}) REFERENCES {people} ({id}))"
        ),
    ] {
        db.execute(&sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    for row in 1..=3 {
        let values: Vec<String> = (0..ODD_COLUMNS.len())
            .map(|at| format!("'{}'", odd_secret(row, at)))
            .collect();
        for sql in [
            format!("INSERT INTO {people} VALUES ({row}, {})", values.join(", ")),
            format!("INSERT INTO {orders} VALUES ({row}, {row})"),
        ] {
            db.execute(&sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    }

    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let key_of = |name: &str| {
        let found: Vec<String> = inspection
            .schema
            .tables
            .keys()
            .filter(|id| id.name == name)
            .map(ToString::to_string)
            .collect();
        assert_eq!(found.len(), 1, "{name}: {found:?}");
        found[0].clone()
    };
    let (people_key, orders_key) = (key_of(ODD_TABLES[0]), key_of(ODD_TABLES[1]));
    for name in [&people_key, &orders_key] {
        plan.tables.get_mut(name).expect("table").rows = RowMode::All;
    }
    let planned = plan.tables.get_mut(&people_key).expect("people");
    for name in ODD_COLUMNS {
        assert!(planned.columns.contains_key(name), "{name}: {planned:?}");
        planned
            .columns
            .insert(name.into(), ColumnRule::new(MaskKind::Format));
    }
    for (table, column) in [(&people_key, "row.id"), (&orders_key, "row.id")] {
        plan.tables
            .get_mut(table)
            .expect("table")
            .columns
            .insert(column.into(), ColumnRule::new(MaskKind::Keep));
    }
    // The names survive a saved plan.
    let plan = CopyPlan::from_toml(&plan.to_toml().expect("save")).expect("load");

    let hidden = |text: &str, what: &str| {
        assert!(!text.contains("Originalvalue"), "{what}: {text}");
    };
    let key = || MaskKey::new("live test secret 123").expect("key");
    let shown = preview(&source, &plan, &key(), &people_key, 5)
        .await
        .expect("preview");
    assert_eq!(shown.rows.len(), 3);
    for row in &shown.rows {
        assert!(format!("{:?}", row.before).contains("Originalvalue"));
        hidden(&format!("{:?}", row.after), "preview");
    }
    let (events, _keep) = unbounded_channel();
    let folder = tempfile::tempdir().expect("folder");
    let script = folder.path().join("odd.sql");
    let request = |plan: &CopyPlan, to_script: bool| CopyRequest {
        source: source.clone(),
        plan: plan.clone(),
        key: key(),
        target: if to_script {
            CopyTarget::Script {
                path: script.clone(),
                overwrite: false,
            }
        } else {
            CopyTarget::Database {
                profile: Box::new(to.clone()),
                production: false,
            }
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };

    // A mask under a name that is not there, as a typing error or a split at
    // the dot would leave it.
    for wrong in ["mail", "E.MAIL ", "[e.mail]", "my.people.e.mail"] {
        let mut broken = plan.clone();
        let columns = &mut broken.tables.get_mut(&people_key).expect("people").columns;
        let rule = columns.remove("e.mail").expect("rule");
        columns.insert(wrong.into(), rule);
        // Even with the real column kept on purpose, so nothing is undecided.
        for keep_real in [false, true] {
            if keep_real {
                broken
                    .tables
                    .get_mut(&people_key)
                    .expect("people")
                    .columns
                    .insert("e.mail".into(), ColumnRule::new(MaskKind::Keep));
            }
            assert!(
                broken
                    .check(&inspection.schema, None)
                    .iter()
                    .any(|problem| {
                        problem.severity == Severity::Block
                            && problem.message.key()
                                == Some("services.masked_copy.problems.unknown_column")
                            && problem.message.fallback().contains(wrong)
                    }),
                "{wrong}"
            );
            assert!(
                preview(&source, &broken, &key(), &people_key, 5)
                    .await
                    .is_err()
            );
            for to_script in [false, true] {
                let request = request(&broken, to_script);
                run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
                    .await
                    .expect_err(wrong);
            }
            assert!(!script.exists(), "{wrong}");
            let mut copy = Session::open(&to).await.expect("target");
            copy.query(&format!("SELECT 1 FROM {people}"))
                .await
                .expect_err("nothing was created");
        }
    }

    for to_script in [false, true] {
        let request = request(&plan, to_script);
        let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
            .await
            .expect("copy");
        assert!(outcome.kept, "{:?}", outcome.leaks);
    }
    let text = std::fs::read_to_string(&script).expect("script");
    hidden(&text, "script");
    if let Ok(keep) = std::env::var("SQLLY_MASKED_COPY_KEEP_SCRIPT") {
        let name = format!("{kind:?}-odd.sql").to_lowercase();
        std::fs::copy(&script, std::path::Path::new(&keep).join(name)).expect("keep");
    }
    let mut copy = Session::open(&to).await.expect("copy");
    for (at, name) in ODD_COLUMNS.iter().enumerate() {
        let found = texts(
            &mut copy,
            &format!("SELECT {} FROM {people} ORDER BY {id}", quote(name)),
        )
        .await;
        assert_eq!(found.len(), 3, "{name}");
        for (row, value) in found.iter().enumerate() {
            hidden(value, name);
            assert!(
                value.starts_with(|c: char| c.is_alphabetic()),
                "{name}: {value}"
            );
            assert_ne!(*value, odd_secret(row + 1, at));
            assert!(
                text.contains(value.as_str()),
                "{name}: {value} is not in the script"
            );
        }
    }
    let joined = copy
        .count(&format!(
            "SELECT count(*) FROM {orders} o JOIN {people} p ON p.{id} = o.{buyer}"
        ))
        .await;
    assert_eq!(joined.expect("join"), 3);
}

async fn odd_names_on(server: Server) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    let (from, to) = (
        format!("masked_copies_{tag}_odd"),
        format!("masked_copies_{tag}_odd_to"),
    );
    rebuild(&server, &[&from, &to], true).await;
    odd_names(profile(&server, &from), profile(&server, &to)).await;
    if std::env::var_os("SQLLY_MASKED_COPY_KEEP").is_none() {
        rebuild(&server, &[&from, &to], false).await;
    }
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_odd_names() {
    odd_names_on(MSSQL).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_odd_names() {
    odd_names_on(PG).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_odd_names() {
    odd_names_on(MYSQL).await;
}

fn sqlite_file(path: &std::path::Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "sqlite",
        path.to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::Environment,
            key: "UNUSED".into(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;
    profile
}

#[tokio::test]
async fn sqlite_odd_names() {
    let folder = tempfile::tempdir().expect("folder");
    let [from, to] = ["from.db", "to.db"].map(|name| folder.path().join(name));
    for path in [&from, &to] {
        rusqlite::Connection::open(path)
            .and_then(|db| db.execute_batch("VACUUM"))
            .expect("an empty database");
    }
    odd_names(sqlite_file(&from), sqlite_file(&to)).await;
}

/// A schema with a dot next to a table with one: two tables, two names.
#[test]
fn names_with_dots_stay_apart() {
    use sqlly_services::masked_copy::TableId;
    let names = [
        TableId::new("a.b", "c"),
        TableId::new("a", "b.c"),
        TableId::new("\"a.b\"", "c"),
        TableId::new("a\"", "b"),
        TableId::new("a", "\"b"),
    ]
    .map(|id| id.to_string());
    for (at, name) in names.iter().enumerate() {
        assert!(!names[..at].contains(name), "{name}");
    }
}

/// What a column that a display mask hides gets here, end to end.
#[tokio::test]
async fn saved_display_masks_are_pointed_out_and_not_applied() {
    use sqlly_core::{MaskRule, RuleScope};
    let folder = tempfile::tempdir().expect("folder");
    let from = folder.path().join("from.db");
    rusqlite::Connection::open(&from)
        .and_then(|db| {
            db.execute_batch(
                "CREATE TABLE members (id INTEGER PRIMARY KEY, tier INTEGER, \"loyal.ref\" VARCHAR(20), grade VARCHAR(20), shown VARCHAR(20));
                 INSERT INTO members VALUES (1, 41, 'abc', 'x', 'y'), (2, 42, 'abd', 'x', 'y');",
            )
        })
        .expect("source");
    let mut source = sqlite_file(&from);
    let plain = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut without = new_plan(&plain.schema);
    plain.fill(&mut without);

    let rule = |pattern: &str, scope| MaskRule {
        pattern: pattern.into(),
        scope,
    };
    source.masking.include = vec![
        rule("tier", RuleScope::ColumnName),
        rule("members.loyal.ref", RuleScope::TableDotColumn),
        rule("*gr?de*", RuleScope::ColumnName),
        rule("/^shown$/", RuleScope::ColumnName),
    ];
    source.masking.exclude = vec![rule("members.shown", RuleScope::TableDotColumn)];
    let saved = source.masking.clone();
    let found = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&found.schema);
    let reasons = found.fill(&mut plan);
    let hidden = ["tier", "loyal.ref", "grade"];
    for name in hidden {
        let suggestion = &reasons[&("members".to_string(), name.to_string())];
        assert!(suggestion.sensitive, "{name}");
        assert!(
            suggestion.rule.mask.hides(),
            "{name}: {:?}",
            suggestion.rule
        );
        assert_eq!(
            suggestion.reason.key(),
            Some("services.masked_copy.suggestions.display_mask"),
            "{name}"
        );
    }
    // The connection says this one is fine to see.
    assert_eq!(
        plan.tables["members"].columns["shown"],
        without.tables["members"].columns["shown"]
    );

    // Decisions already made stay, and are warned about before and after.
    for rule in without
        .tables
        .get_mut("members")
        .expect("members")
        .columns
        .values_mut()
    {
        *rule = ColumnRule::new(MaskKind::Keep);
    }
    without.tables.get_mut("members").expect("members").rows = RowMode::All;
    let kept = without.clone();
    found.fill(&mut without);
    assert_eq!(without, kept, "nothing is applied silently");
    let warned =
        |messages: Vec<String>| {
            for name in hidden {
                assert!(
                    messages.iter().any(|text| text.contains(name)
                        && text.contains("Display masks are not applied")),
                    "{name}: {messages:?}"
                );
            }
            assert!(
                !messages.iter().any(|text| text.contains("shown")),
                "{messages:?}"
            );
        };
    let schema = sqlly_services::masked_copy::load_schema(&source)
        .await
        .expect("schema");
    warned(
        without
            .check(&schema, None)
            .iter()
            .map(|problem| problem.message.fallback().to_string())
            .collect(),
    );
    let (events, _keep) = unbounded_channel();
    let request = CopyRequest {
        source: source.clone(),
        plan: without,
        key: MaskKey::new("live test secret 123").expect("key"),
        target: CopyTarget::Script {
            path: folder.path().join("copy.sql"),
            overwrite: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("copy");
    warned(
        outcome
            .warnings
            .iter()
            .map(|warning| warning.fallback().to_string())
            .collect(),
    );
    assert_eq!(source.masking, saved);
}

/// Keeps everything any crate reports, at every level.
#[derive(Clone, Default)]
struct Heard(std::sync::Arc<std::sync::Mutex<String>>);

impl tracing::field::Visit for Heard {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let mut all = self.0.lock().expect("log");
        all.push_str(&format!("{field}={value:?}\n"));
    }
}

impl tracing::Subscriber for Heard {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        span.record(&mut self.clone());
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut self.clone());
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

const PHONE: &str = "MARKERPHONE7731";
const CODE: &str = "MARKERCODE7731";

/// A condition whose failure makes the database quote a phone number, and an
/// index in the copy whose failure makes it quote a code.
async fn no_error_quotes_a_value(
    source: ConnectionProfile,
    target: ConnectionProfile,
    condition: &str,
    codes: [&str; 2],
) {
    use tracing::instrument::WithSubscriber;
    let heard = Heard::default();
    let mut db = Session::open(&source).await.expect("source");
    let mut copy = Session::open(&target).await.expect("target");
    for sql in [
        "CREATE TABLE people (id int NOT NULL PRIMARY KEY, phone varchar(60), code varchar(60))",
        &format!("INSERT INTO people VALUES (1, '{PHONE}', '{CODE}'), (2, '{PHONE}', '{CODE}')"),
    ] {
        db.execute(sql).await.expect(sql);
    }
    for sql in [
        "CREATE TABLE people (id int NOT NULL PRIMARY KEY, phone varchar(60), code varchar(60))",
        "CREATE UNIQUE INDEX one_code ON people (code)",
    ] {
        copy.execute(sql).await.expect(sql);
    }
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let name = plan.tables.keys().next().expect("people").clone();
    let people = plan.tables.get_mut(&name).expect("people");
    people.rows = RowMode::Start;
    for (column, rule) in &mut people.columns {
        *rule = ColumnRule::new(if column == "phone" {
            MaskKind::Null
        } else {
            MaskKind::Keep
        });
    }
    let mut asking = plan.clone();
    asking.tables.get_mut(&name).expect("people").condition = Some(condition.into());
    let direct = |plan: &CopyPlan| CopyRequest {
        source: source.clone(),
        plan: plan.clone(),
        key: MaskKey::new("live test secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(target.clone()),
            production: false,
        },
        create_structure: false,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, mut seen) = unbounded_channel();
    let key = MaskKey::new("live test secret 123").expect("key");
    let services = Services::new();
    let folder = tempfile::tempdir().expect("folder");
    let mut script = direct(&asking);
    script.create_structure = true;
    script.target = CopyTarget::Script {
        path: folder.path().join("copy.sql"),
        overwrite: false,
    };
    let stop = CopyCancel::default();
    let work = async {
        [
            count_rows(&source, &asking, &stop, &events).await.err(),
            preview(&source, &asking, &key, &name, 5).await.err(),
            run_copy(&services, &script, &stop, &events).await.err(),
            run_copy(&services, &direct(&asking), &stop, &events)
                .await
                .err(),
            run_copy(&services, &direct(&plan), &stop, &events)
                .await
                .err(),
        ]
    };
    let errors = work.with_subscriber(heard.clone()).await;
    for (at, error) in errors.iter().enumerate() {
        let error = error.as_ref().unwrap_or_else(|| panic!("step {at} ran"));
        let text = format!("{error}\n{error:?}");
        assert!(!text.contains("MARKER"), "step {at}: {text}");
        let code = codes[usize::from(at == 4)];
        assert!(text.contains(code), "step {at}: {text}");
        assert!(text.contains(&name), "step {at}: {text}");
        assert_eq!(text.contains(condition), at < 4, "step {at}: {text}");
    }
    while let Ok(event) = seen.try_recv() {
        assert!(!format!("{event:?}").contains("MARKER"), "{event:?}");
    }
    let heard = heard.0.lock().expect("log").clone();
    assert!(!heard.contains("MARKER"), "{heard}");
    assert_eq!(
        std::fs::read_dir(folder.path()).expect("folder").count(),
        0,
        "no script is left"
    );
}

async fn no_error_quotes_a_value_on(server: Server, condition: &str, codes: [&str; 2]) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let name = |end: &str| format!("masked_copies_{:?}_{end}", server.kind).to_lowercase();
    let (from, to) = (name("quiet"), name("quiet_to"));
    rebuild(&server, &[&from, &to], true).await;
    no_error_quotes_a_value(
        profile(&server, &from),
        profile(&server, &to),
        condition,
        codes,
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_errors_quote_no_values() {
    no_error_quotes_a_value_on(MSSQL, "phone > 100", ["245", "2601"]).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_errors_quote_no_values() {
    no_error_quotes_a_value_on(PG, "phone::int > 100", ["22P02", "23505"]).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_errors_quote_no_values() {
    no_error_quotes_a_value_on(
        MYSQL,
        "EXTRACTVALUE(1, CONCAT('~', phone)) = 'x'",
        ["1105", "1062"],
    )
    .await;
}

#[tokio::test]
async fn sqlite_errors_quote_no_values() {
    let folder = tempfile::tempdir().expect("folder");
    let file = |name: &str| {
        let path = folder.path().join(name);
        rusqlite::Connection::open(&path).expect("file");
        sqlite_file(&path)
    };
    no_error_quotes_a_value(
        file("from.db"),
        file("to.db"),
        "json_extract('{}', phone) IS NULL",
        ["error 1.", "error 2067."],
    )
    .await;
}

/// A source whose name needs escaping, on the server the copy is on: its
/// trigger must not write back.
#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_bracket_in_the_database_name() {
    let mut home = Session::open(&profile(&MSSQL, "master"))
        .await
        .expect("home");
    const FROM: &str = "masked_copies_a]b";
    const TO: &str = "masked_copies_a_b_to";
    for name in ["[masked_copies_a]]b]", "[masked_copies_a_b_to]"] {
        home.execute(&format!("DROP DATABASE IF EXISTS {name}"))
            .await
            .expect("drop");
        home.execute(&format!("CREATE DATABASE {name}"))
            .await
            .expect("create");
    }
    let source = profile(&MSSQL, FROM);
    let mut db = Session::open(&source).await.expect("source");
    for sql in [
        "CREATE TABLE people (id int NOT NULL PRIMARY KEY, n int)",
        "CREATE TABLE audit (n int)",
        "INSERT INTO people VALUES (1, 1)",
        "CREATE TRIGGER noted ON people AFTER INSERT AS INSERT INTO [masked_copies_a]]b].dbo.audit SELECT n FROM inserted",
    ] {
        db.execute(sql).await.expect(sql);
    }
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    for table in plan.tables.values_mut() {
        table.rows = RowMode::All;
        for rule in table.columns.values_mut() {
            *rule = ColumnRule::new(MaskKind::Keep);
        }
    }
    let (events, _keep) = unbounded_channel();
    let request = CopyRequest {
        source: source.clone(),
        plan,
        key: MaskKey::new("live test secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(profile(&MSSQL, TO)),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("copy");
    let mut copy = Session::open(&profile(&MSSQL, TO)).await.expect("copy");
    copy.execute("INSERT INTO people VALUES (9, 9)")
        .await
        .expect("insert");
    let count = "SELECT COUNT(*) FROM dbo.audit";
    assert_eq!(db.count(count).await.expect("source"), 0, "written back");
    assert_eq!(copy.count(count).await.expect("copy"), 1, "trigger copied");
}

#[test]
fn a_condition_takes_no_locks() {
    use sqlly_services::masked_copy::{Column, DatabaseSchema, Table, TableId, TypeClass};
    let id = TableId::new("dbo", "people");
    let schema = |engine| DatabaseSchema {
        engine,
        tables: [(
            id.clone(),
            Table {
                id: id.clone(),
                columns: vec![Column::new("id", "int", TypeClass::Integer)],
                key: vec!["id".into()],
                ..Table::default()
            },
        )]
        .into(),
        relationships: Vec::new(),
        functions: Default::default(),
        unknowns: Default::default(),
        login: Default::default(),
    };
    let keys = |engine, text: &str, order: bool| -> Vec<&'static str> {
        let schema = schema(engine);
        let mut plan = new_plan(&schema);
        let people = plan.tables.values_mut().next().expect("people");
        people.rows = RowMode::Start;
        if order {
            people.order = Some(text.into());
        } else {
            people.condition = Some(text.into());
        }
        plan.check(&schema, None)
            .iter()
            .filter(|problem| problem.severity == Severity::Block)
            .filter_map(|problem| problem.message.key())
            .filter(|key| key.contains("condition"))
            .collect()
    };
    let locks = "services.masked_copy.problems.condition_locks";
    use CopyEngine::{MySql, Postgres, SqlServer};
    for hint in [
        "TABLOCK",
        "TABLOCKX",
        "XLOCK",
        "UPDLOCK",
        "HOLDLOCK",
        "SERIALIZABLE",
        "REPEATABLEREAD",
        "PAGLOCK",
        "RowLock",
        "READCOMMITTEDLOCK",
    ] {
        for text in [
            format!("id IN (SELECT id FROM t WITH ({hint}))"),
            format!("id IN (SELECT id FROM t WITH(NOLOCK, {hint}))"),
            format!("id IN (SELECT id FROM t WITH (INDEX(1) {hint}))"),
            format!("id IN (SELECT id FROM [t] ({hint}))"),
            format!("id IN (SELECT a.id FROM s JOIN dbo.t AS a\n({hint}) ON a.id = s.id)"),
            format!("id IN (SELECT a.id FROM s, t a WITH (READPAST {hint}))"),
            format!("id IN (SELECT a.id FROM (dbo.a ({hint}) JOIN dbo.b ON a.id = b.id))"),
            format!(
                "id IN (SELECT a.id FROM s, ((a ({hint}) JOIN b ON a.id = b.id) JOIN c ON 1 = 1))"
            ),
        ] {
            assert_eq!(keys(SqlServer, &text, false), [locks], "{text}");
        }
        for text in [
            format!("{hint} = 1"),
            format!("({hint}) = 1 AND id IN ({hint})"),
            format!("[{hint}] = 1 OR note = 'WITH ({hint})'"),
            format!("COALESCE(id, {hint}) = 1"),
            format!("id IN (SELECT {hint} FROM t WHERE ABS({hint}) > 1)"),
            format!("id IN (SELECT id FROM t WITH (NOLOCK) WHERE t.{hint} IN ({hint}, 2))"),
            format!("id IN (SELECT x FROM t CROSS APPLY (VALUES ({hint})) AS v(x))"),
            format!("id IN (SELECT id FROM (SELECT ABS({hint}) AS id FROM t) AS d)"),
            format!("id IN (SELECT a.id FROM (a JOIN b ON ABS({hint}) = 1))"),
            format!("EXISTS (SELECT 1 FROM OPENJSON(note) WITH ({hint} int '$.x') j)"),
        ] {
            assert_eq!(keys(SqlServer, &text, false), [""; 0], "{text}");
        }
    }
    assert_eq!(
        keys(SqlServer, "id OPTION (TABLE HINT(people, TABLOCKX))", true),
        [locks]
    );
    for (engine, text, order) in [
        (Postgres, "id IN (SELECT id FROM t FOR SHARE)", false),
        (
            Postgres,
            "id IN (SELECT id FROM t FOR KEY SHARE OF t)",
            false,
        ),
        (Postgres, "id FOR SHARE", true),
        (MySql, "id FOR SHARE SKIP LOCKED", true),
        (MySql, "id LOCK IN SHARE MODE", true),
        (MySql, "id IN (SELECT id FROM t LOCK IN SHARE MODE)", false),
    ] {
        assert_eq!(keys(engine, text, order), [locks], "{text}");
    }
    // `UPDATE` was refused before, wherever it stands.
    for text in ["id FOR UPDATE", "id FOR NO KEY UPDATE"] {
        assert_eq!(keys(Postgres, text, true).len(), 1, "{text}");
    }
    for text in [
        "substring(note for share) = 'x'",
        "share = 1 AND \"key\" = 2",
        "id IN (SELECT share FROM t)",
    ] {
        assert_eq!(keys(Postgres, text, false), [""; 0], "{text}");
    }
}

/// Held inline, a run fills most of the 2 MB stack of a debug-build thread.
#[tokio::test]
async fn a_run_takes_little_stack_from_its_caller() {
    let source = sqlite_file(std::path::Path::new("not-opened.db"));
    let plan = new_plan(&sqlly_services::masked_copy::DatabaseSchema {
        engine: CopyEngine::Sqlite,
        tables: Default::default(),
        relationships: Vec::new(),
        functions: Default::default(),
        unknowns: Default::default(),
        login: Default::default(),
    });
    let key = MaskKey::new("live test secret 123").expect("key");
    let request = CopyRequest {
        source: source.clone(),
        plan: plan.clone(),
        key: key.clone(),
        target: CopyTarget::Script {
            path: "not-written.sql".into(),
            overwrite: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (services, stop) = (Services::new(), CopyCancel::default());
    let (events, _keep) = unbounded_channel();
    for size in [
        size_of_val(&inspect(&source, &stop)),
        size_of_val(&count_rows(&source, &plan, &stop, &events)),
        size_of_val(&preview(&source, &plan, &key, "people", 5)),
        size_of_val(&run_copy(&services, &request, &stop, &events)),
    ] {
        assert!(size < 1024, "{size} bytes");
    }
}

/// SQLly reads a condition without recursion, and the database refuses what
/// is too deep for it.
#[tokio::test]
async fn a_deeply_nested_condition_does_no_harm() {
    let folder = tempfile::tempdir().expect("folder");
    let from = folder.path().join("from.db");
    rusqlite::Connection::open(&from)
        .and_then(|db| {
            db.execute_batch(
                "CREATE TABLE people (id INTEGER PRIMARY KEY); INSERT INTO people VALUES (1);",
            )
        })
        .expect("source");
    let source = sqlite_file(&from);
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let deep = 100_000;
    for condition in [
        format!("{}id > 0{}", "(".repeat(deep), ")".repeat(deep)),
        format!("{}id > 0", "NOT ".repeat(deep)),
        format!(
            "{}1{}",
            "CASE WHEN id > 0 THEN ".repeat(deep),
            " END".repeat(deep)
        ),
        format!(
            "{}1 = 1{}",
            "id IN (SELECT id FROM people WHERE ".repeat(deep),
            ")".repeat(deep)
        ),
    ] {
        let people = plan.tables.get_mut("people").expect("people");
        people.rows = RowMode::Start;
        people.condition = Some(condition);
        for (at, error) in try_all(&source, &plan, "people").await.iter().enumerate() {
            let error = error.as_deref().unwrap_or("ran");
            assert!(error.contains("with error "), "step {at}: {error:.200}");
            assert!(error.len() < 1000, "step {at}: {}", error.len());
        }
    }
}

/// SQLite reads statements on a thread of its own, the same in the app, the
/// CLI and here. Up to its limits it has to accept them, past those refuse.
#[tokio::test]
async fn conditions_up_to_the_limit_of_sqlite_run() {
    let folder = tempfile::tempdir().expect("folder");
    let from = folder.path().join("from.db");
    rusqlite::Connection::open(&from)
        .and_then(|db| {
            db.execute_batch(
                "CREATE TABLE people (id INTEGER PRIMARY KEY); INSERT INTO people VALUES (1);",
            )
        })
        .expect("source");
    let source = sqlite_file(&from);
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let (events, _keep) = unbounded_channel();
    type Shape = fn(usize) -> String;
    let shapes: [(&str, Shape); 4] = [
        ("brackets", |n| {
            format!("{}id > 0{}", "(".repeat(n), ")".repeat(n))
        }),
        ("not", |n| format!("{}id > 0", "NOT NOT ".repeat(n))),
        ("case", |n| {
            format!(
                "{}1{}",
                "CASE WHEN id > 0 THEN ".repeat(n),
                " END".repeat(n)
            )
        }),
        ("subquery", |n| {
            format!(
                "{}1 = 1{}",
                "id IN (SELECT id FROM people WHERE ".repeat(n),
                ")".repeat(n)
            )
        }),
    ];
    for (name, shape) in shapes {
        // The deepest that runs, and so every step on the way there.
        let (mut runs, mut fails) = (1, 4_000);
        while fails - runs > 1 {
            let depth = (runs + fails) / 2;
            let people = plan.tables.get_mut("people").expect("people");
            people.rows = RowMode::Start;
            people.condition = Some(shape(depth));
            match count_rows(&source, &plan, &CopyCancel::default(), &events).await {
                Ok(report) => {
                    assert_eq!(report.rows, 1, "{name} {depth}");
                    runs = depth;
                }
                Err(error) => {
                    let error = error.to_string();
                    assert!(error.contains("with error "), "{name} {depth}: {error}");
                    fails = depth;
                }
            }
        }
        println!("{name}: {runs} levels run, {fails} are refused");
        assert!(runs > 1, "{name}");
    }
}

/// A child table's own condition is named when following a relationship to it
/// fails.
#[tokio::test]
async fn a_failing_condition_on_related_rows_is_named() {
    let folder = tempfile::tempdir().expect("folder");
    let from = folder.path().join("from.db");
    rusqlite::Connection::open(&from)
        .and_then(|db| {
            db.execute_batch(&format!(
                "CREATE TABLE people (id INTEGER PRIMARY KEY);
                 CREATE TABLE notes (id INTEGER PRIMARY KEY, person INTEGER REFERENCES people(id), note TEXT);
                 INSERT INTO people VALUES (1); INSERT INTO notes VALUES (1, 1, '{PHONE}');"
            ))
        })
        .expect("source");
    let source = sqlite_file(&from);
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    plan.tables.get_mut("people").expect("people").rows = RowMode::Start;
    let notes = plan.tables.get_mut("notes").expect("notes");
    notes.rows = RowMode::Related;
    let condition = "json_extract('{}', note) IS NULL";
    notes.condition = Some(condition.into());
    let (events, _keep) = unbounded_channel();
    let error = count_rows(&source, &plan, &CopyCancel::default(), &events)
        .await
        .expect_err("a bad path")
        .to_string();
    assert!(
        error.contains("notes") && error.contains(condition),
        "{error}"
    );
    assert!(!error.contains("MARKER"), "{error}");
}

/// What fails around the rows says which table, step and foreign key, in names
/// that come from the catalog.
async fn failing_steps(server: Server, code: &str, refused: &str) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let name = |end: &str| format!("masked_copies_{:?}_{end}", server.kind).to_lowercase();
    let (from, to) = (name("steps"), name("steps_to"));
    rebuild(&server, &[&from, &to], true).await;
    let source = profile(&server, &from);
    let mut db = Session::open(&source).await.expect("source");
    // The source does not know the foreign key, so an orphan is no surprise.
    for sql in [
        "CREATE TABLE people (id int NOT NULL PRIMARY KEY, n int)",
        "CREATE TABLE notes (id int NOT NULL PRIMARY KEY, person int)",
        "INSERT INTO people VALUES (1, 1)",
        "INSERT INTO notes VALUES (1, 1), (2, 77310)",
    ] {
        db.execute(sql).await.expect(sql);
    }
    let mut copy = Session::open(&profile(&server, &to)).await.expect("target");
    for sql in [
        "CREATE TABLE people (id int NOT NULL PRIMARY KEY, n int)",
        "CREATE TABLE notes (id int NOT NULL PRIMARY KEY, person int, CONSTRAINT notes_person FOREIGN KEY (person) REFERENCES people(id))",
    ] {
        copy.execute(sql).await.expect(sql);
    }
    let inspection = inspect(&source, &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    for table in plan.tables.values_mut() {
        table.rows = RowMode::All;
        for rule in table.columns.values_mut() {
            *rule = ColumnRule::new(MaskKind::Keep);
        }
    }
    let request = |replace_rows| CopyRequest {
        source: source.clone(),
        plan: plan.clone(),
        key: MaskKey::new("live test secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(profile(&server, &to)),
            production: false,
        },
        create_structure: false,
        replace_rows,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let (services, stop) = (Services::new(), CopyCancel::default());
    let error = run_copy(&services, &request(false), &stop, &events)
        .await
        .expect_err("an orphan");
    let text = format!("{error} {error:?}");
    for part in ["errors.foreign_key_failed", "notes_person", "people", code] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("77310"), "{text}");
    assert_eq!(
        copy.count("SELECT count(*) FROM notes")
            .await
            .expect("rows"),
        0
    );

    // A rule only the copy has.
    copy.execute("ALTER TABLE people ADD CONSTRAINT small CHECK (n < 1)")
        .await
        .expect("check");
    let error = run_copy(&services, &request(false), &stop, &events)
        .await
        .expect_err("a row the copy refuses");
    let text = format!("{error} {error:?}");
    for part in ["errors.write_failed", "people", refused] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_failing_steps_are_named() {
    failing_steps(MSSQL, "547", "547").await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_failing_steps_are_named() {
    failing_steps(PG, "23503", "23514").await;
}

/// What a copy is made of, on one engine.
struct Made {
    /// An ordinary database, with foreign keys to a unique constraint and to a
    /// unique index.
    setup: &'static [&'static str],
    /// Takes a constraint, an index and a trigger away from the copy, with
    /// the label the result gives for each.
    take: &'static [(&'static str, &'static str)],
    /// Puts a personal value in a check and in a default.
    personal: &'static [&'static str],
    /// Whether that check can be left out of the copy.
    left_out: bool,
    /// Changes the default.
    change: &'static str,
}

/// Every row, and nothing left that only SQLly has decided.
async fn reviewed(source: &ConnectionProfile) -> CopyPlan {
    let found = Box::pin(inspect(source, &CopyCancel::default()))
        .await
        .expect("inspect");
    let mut plan = new_plan(&found.schema);
    found.fill(&mut plan);
    for table in plan.tables.values_mut() {
        table.rows = RowMode::All;
        for rule in table.columns.values_mut() {
            rule.suggested = false;
            if rule.mask == MaskKind::Undecided {
                *rule = ColumnRule::new(MaskKind::Keep);
            }
        }
    }
    plan
}

async fn made_of(
    source: ConnectionProfile,
    to: ConnectionProfile,
    script: &std::path::Path,
    case: Made,
) {
    let clear = |outcome: &sqlly_services::masked_copy::CopyOutcome| {
        assert!(outcome.kept);
        let points: Vec<&str> = outcome.points.iter().map(|p| p.fallback()).collect();
        assert!(points.is_empty(), "{points:?}");
        assert!(!outcome.unapproved());
    };
    let mut db = Session::open(&source).await.expect("source");
    for sql in case.setup {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let plan = reviewed(&source).await;
    let database = || CopyTarget::Database {
        profile: Box::new(to.clone()),
        production: false,
    };
    let to_script = || CopyTarget::Script {
        path: script.to_path_buf(),
        overwrite: true,
    };
    let mut request = CopyRequest {
        source: source.clone(),
        plan,
        key: MaskKey::new("live parts secret 123").expect("key"),
        target: to_script(),
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let (services, cancel) = (Services::new(), CopyCancel::default());
    let outcome = run_copy(&services, &request, &cancel, &events)
        .await
        .expect("script");
    clear(&outcome);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.fallback().contains("only compares names"))
    );
    request.target = database();
    clear(
        &run_copy(&services, &request, &cancel, &events)
            .await
            .expect("copy"),
    );

    let tables: Vec<TableId> = sqlly_services::masked_copy::load_schema(&source)
        .await
        .expect("schema")
        .tables
        .into_keys()
        .collect();
    let mut copy = Session::open(&to).await.expect("copy");
    let mut expected = Vec::new();
    for (sql, label) in case.take {
        copy.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        expected.push((*label).to_string());
        let mut found = parts::differences(&mut db, &mut copy, &tables)
            .await
            .expect("compare");
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
    }
    drop(copy);

    // Personal text in definitions. Nothing here repeats it.
    for sql in case.personal {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    request.plan = reviewed(&source).await;
    for table in request.plan.tables.values_mut() {
        for column in ["who", "boss"] {
            if let Some(rule) = table.columns.get_mut(column) {
                *rule = ColumnRule::new(MaskKind::Keep);
            }
        }
    }
    request.target = to_script();
    let outcome = run_copy(&services, &request, &cancel, &events)
        .await
        .expect("script");
    assert!(outcome.unapproved());
    let said: Vec<&str> = outcome
        .points
        .iter()
        .chain(&outcome.warnings)
        .map(|p| p.fallback())
        .collect();
    let said = said.join("\n");
    assert!(!said.contains("corp.test"), "{said}");
    let checks = if case.left_out {
        "was not copied"
    } else {
        "CHECK holds text"
    };
    assert_eq!(said.matches(checks).count(), 1, "{said}");
    assert_eq!(said.matches("DEFAULT holds text").count(), 1, "{said}");
    assert_eq!(outcome.points.len(), 2, "{said}");
    let written = std::fs::read_to_string(script).expect("script");
    assert_eq!(written.contains("guard@corp.test"), !case.left_out);
    assert!(!format!("{:?}", outcome.acceptable).contains("corp.test"));

    // Accepted for something else, then for this, then changed.
    let accepted = outcome.acceptable.clone();
    request.plan.accepted = accepted.clone();
    for point in &mut request.plan.accepted {
        point.object.push('x');
    }
    let outcome = run_copy(&services, &request, &cancel, &events)
        .await
        .expect("other");
    assert_eq!((outcome.points.len(), outcome.accepted.len()), (2, 0));
    let mut text = request.plan.to_toml().expect("plan");
    for point in &accepted {
        text.push_str(&point.plan_text());
    }
    request.plan = CopyPlan::from_toml(&text).expect("the lines go at the end");
    let outcome = run_copy(&services, &request, &cancel, &events)
        .await
        .expect("accepted");
    clear(&outcome);
    assert_eq!(outcome.accepted.len(), 2);
    db.execute(case.change).await.expect("change");
    let outcome = run_copy(&services, &request, &cancel, &events)
        .await
        .expect("changed");
    assert!(outcome.unapproved());
    assert!(!outcome.points.is_empty());
}

async fn made_of_on(server: Server, case: Made) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    let (from, to) = (
        format!("masked_copies_{tag}_msrc"),
        format!("masked_copies_{tag}_mdst"),
    );
    rebuild(&server, &[&from, &to], true).await;
    let folder = tempfile::tempdir().expect("folder");
    made_of(
        profile(&server, &from),
        profile(&server, &to),
        &folder.path().join("made.sql"),
        case,
    )
    .await;
    rebuild(&server, &[&from, &to], false).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_copies_have_every_part() {
    made_of_on(MSSQL, Made {
        setup: &[
            "CREATE TABLE par (id int NOT NULL, code varchar(10) NOT NULL, other int NOT NULL, [o]]dd's] int, CONSTRAINT pk_par PRIMARY KEY NONCLUSTERED (id), CONSTRAINT uq_par UNIQUE CLUSTERED (code DESC, other), CONSTRAINT [uq ]]o'dd] UNIQUE (other))",
            "CREATE UNIQUE INDEX ux_par ON par (id, other)",
            "CREATE TABLE kid (id int IDENTITY(5,2) NOT NULL PRIMARY KEY, code varchar(10), other int REFERENCES par(other), par int, n int NOT NULL DEFAULT 7, m int CONSTRAINT ck_m CHECK (m > 0), dbl AS (n * 2) PERSISTED, CONSTRAINT fk_unique FOREIGN KEY (code, other) REFERENCES par(code, other), CONSTRAINT fk_index FOREIGN KEY (par, other) REFERENCES par(id, other), CHECK (n < 1000), CONSTRAINT ck_far CHECK NOT FOR REPLICATION (m < 1000))",
            "ALTER TABLE kid WITH NOCHECK ADD CONSTRAINT [ck o]]f'f] CHECK (n <> 5)",
            "ALTER TABLE kid NOCHECK CONSTRAINT [ck o]]f'f]",
            "ALTER TABLE kid WITH NOCHECK ADD CONSTRAINT ck_untrusted CHECK (n <> 6)",
            "CREATE INDEX ix_plain ON kid (n DESC) INCLUDE (m)",
            "CREATE UNIQUE INDEX ux_filtered ON kid (m) WHERE m IS NOT NULL",
            "INSERT INTO par VALUES (1, 'a', 4, NULL)",
            "INSERT INTO kid (code, other, par, m) VALUES ('a', 4, 1, 3)",
            "CREATE TRIGGER tr_kid ON kid AFTER INSERT AS SET NOCOUNT ON",
        ],
        take: &[
            ("ALTER TABLE kid DROP CONSTRAINT ck_m", "dbo.kid: CHECK ck_m"),
            ("DROP INDEX ix_plain ON kid", "dbo.kid: INDEX ix_plain"),
            ("DROP TRIGGER tr_kid", "dbo.kid: TRIGGER tr_kid"),
        ],
        personal: &[
            "ALTER TABLE kid ADD CONSTRAINT ck_who CHECK (code <> 'guard@corp.test')",
            "ALTER TABLE kid ADD who varchar(40) CONSTRAINT df_who DEFAULT 'boss@corp.test'",
        ],
        left_out: true,
        change: "ALTER TABLE kid DROP CONSTRAINT df_who; ALTER TABLE kid ADD CONSTRAINT df_who DEFAULT 'chef@corp.test' FOR who",
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_copies_have_every_part() {
    made_of_on(PG, Made {
        setup: &[
            "CREATE TABLE par (id int PRIMARY KEY, code varchar(10) NOT NULL CONSTRAINT uq_par UNIQUE, other int NOT NULL, late int UNIQUE DEFERRABLE INITIALLY DEFERRED)",
            "CREATE UNIQUE INDEX ux_par ON par (other)",
            "CREATE TABLE kid (id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, code varchar(10) REFERENCES par(code), other int REFERENCES par(other), n int NOT NULL DEFAULT 7, m int CONSTRAINT ck_m CHECK (m > 0), dbl int GENERATED ALWAYS AS (n * 2) STORED, r int4range, CONSTRAINT ex_r EXCLUDE USING gist (r WITH &&))",
            "CREATE INDEX ix_plain ON kid (n DESC) INCLUDE (m)",
            "CREATE UNIQUE INDEX ux_filtered ON kid (m) WHERE m IS NOT NULL",
            "INSERT INTO par VALUES (1, 'a', 4, 1)",
            "INSERT INTO kid (code, other, m, r) VALUES ('a', 4, 3, '[1,3)')",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
            "CREATE TRIGGER tr_kid BEFORE INSERT ON kid FOR EACH ROW EXECUTE FUNCTION f()",
        ],
        take: &[
            ("ALTER TABLE kid DROP CONSTRAINT ex_r", "public.kid: EXCLUDE ex_r"),
            ("DROP INDEX ix_plain", "public.kid: INDEX ix_plain"),
            ("DROP TRIGGER tr_kid ON kid", "public.kid: TRIGGER tr_kid"),
        ],
        personal: &[
            "ALTER TABLE kid ADD CONSTRAINT ck_who CHECK (code <> 'guard@corp.test')",
            "ALTER TABLE kid ADD who varchar(40) DEFAULT 'boss@corp.test'",
            // Only the definition is to hold it.
            "UPDATE kid SET who = NULL",
        ],
        left_out: false,
        change: "ALTER TABLE kid ALTER who SET DEFAULT 'chef@corp.test'",
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_copies_have_every_part() {
    made_of_on(MYSQL, Made {
        setup: &[
            "CREATE TABLE par (id int PRIMARY KEY, code varchar(10) NOT NULL, UNIQUE KEY uq_par (code), FULLTEXT KEY ft (code))",
            "CREATE TABLE kid (id int AUTO_INCREMENT PRIMARY KEY, code varchar(10), n int NOT NULL DEFAULT 7, m int, dbl int AS (n * 2) STORED, KEY ix_plain (n DESC), UNIQUE KEY ux_m (m), CONSTRAINT ck_m CHECK (m > 0), CONSTRAINT fk_kid FOREIGN KEY (code) REFERENCES par(code))",
            "INSERT INTO par VALUES (1, 'a')",
            "INSERT INTO kid (code, m) VALUES ('a', 3)",
            "CREATE TRIGGER tr_kid BEFORE INSERT ON kid FOR EACH ROW SET NEW.n = NEW.n",
        ],
        take: &[
            ("ALTER TABLE kid DROP CHECK ck_m", "kid: CHECK ck_m"),
            ("DROP INDEX ix_plain ON kid", "kid: INDEX ix_plain"),
            ("DROP TRIGGER tr_kid", "kid: TRIGGER tr_kid"),
        ],
        personal: &[
            "ALTER TABLE kid ADD CONSTRAINT ck_who CHECK (code <> 'guard@corp.test')",
            "ALTER TABLE kid ADD who varchar(40) DEFAULT 'boss@corp.test'",
            // Only the definition is to hold it.
            "UPDATE kid SET who = NULL",
        ],
        left_out: false,
        change: "ALTER TABLE kid ALTER who SET DEFAULT 'chef@corp.test'",
    })
    .await;
}

#[tokio::test]
async fn sqlite_copies_have_every_part() {
    let folder = tempfile::tempdir().expect("folder");
    made_of(
        sqlite_file(&folder.path().join("source.db")),
        sqlite_file(&folder.path().join("copy.db")),
        &folder.path().join("made.sql"),
        Made {
            setup: &[
                "CREATE TABLE par (id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, other INTEGER)",
                "CREATE UNIQUE INDEX ux_par ON par (other)",
                "CREATE TABLE kid (id INTEGER PRIMARY KEY, code TEXT REFERENCES par(code), other INTEGER REFERENCES par(other), n INTEGER NOT NULL DEFAULT 7, CONSTRAINT ck_n CHECK (n > 0))",
                "CREATE INDEX ix_plain ON kid (n DESC)",
                "INSERT INTO par VALUES (1, 'a', 4)",
                "INSERT INTO kid (code, other) VALUES ('a', 4)",
                "CREATE TRIGGER tr_kid AFTER INSERT ON kid BEGIN SELECT 1; END",
            ],
            take: &[
                ("DROP INDEX ix_plain", "kid: INDEX ix_plain"),
                ("DROP TRIGGER tr_kid", "kid: TRIGGER tr_kid"),
                // A constraint only goes with its table.
                ("DROP TABLE kid; CREATE TABLE kid (id INTEGER PRIMARY KEY, code TEXT REFERENCES par(code), other INTEGER REFERENCES par(other), n INTEGER NOT NULL DEFAULT 7)", "kid: TABLE kid"),
            ],
            personal: &[
                "CREATE TABLE who (id INTEGER PRIMARY KEY, code TEXT CHECK (code <> 'guard@corp.test'), boss TEXT DEFAULT 'boss@corp.test')",
            ],
            left_out: false,
            change: "DROP TABLE who; CREATE TABLE who (id INTEGER PRIMARY KEY, code TEXT CHECK (code <> 'guard@corp.test'), boss TEXT DEFAULT 'chef@corp.test')",
        },
    )
    .await;
}

/// One source, and what the result says about it.
struct Told {
    /// Runs in the source and the copy, before `same` is compared.
    run: &'static [&'static str],
    same: &'static [&'static str],
    setup: &'static [&'static str],
    /// Points of the script and the database, in any order.
    script: &'static [&'static str],
    database: &'static [&'static str],
    /// In the script, on one line.
    written: &'static [&'static str],
}

/// Runs a script as a client does that sends one statement after the other.
async fn replay(script: &str, to: &ConnectionProfile) {
    let mut target = Session::open(to).await.expect("replay");
    if to.database_type == DatabaseType::Sqlite {
        target.execute(script).await.expect("replay");
        return;
    }
    let mut units = Vec::new();
    let mut splitter = sqlly_lang::sqllex::StreamSplitter::new(to.database_type.family());
    splitter.push(script, &mut units);
    let _ = splitter.finish(&mut units);
    for unit in units {
        target
            .execute(&unit.text)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", unit.text));
    }
}

/// Copies to a script and to a database, and runs the script as well. The
/// result says exactly what is expected, once each; both copies hold every
/// row and every part, but for what is said. All of it can be accepted.
async fn told(source: ConnectionProfile, targets: [ConnectionProfile; 2], case: Told) {
    let folder = tempfile::tempdir().expect("folder");
    let path = folder.path().join("told.sql");
    let mut db = Session::open(&source).await.expect("source");
    for sql in case.setup {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    drop(db);
    let mut plan = reviewed(&source).await;
    for table in plan.tables.values_mut() {
        // Suggested for its name alone.
        if let Some(rule) = table.columns.get_mut("password_state") {
            *rule = ColumnRule::new(MaskKind::Keep);
        }
    }
    let mut request = CopyRequest {
        source: source.clone(),
        plan,
        key: MaskKey::new("live parts secret 123").expect("key"),
        target: CopyTarget::Script {
            path: path.clone(),
            overwrite: true,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let (services, cancel) = (Services::new(), CopyCancel::default());
    let tables: Vec<TableId> = sqlly_services::masked_copy::load_schema(&source)
        .await
        .expect("schema")
        .tables
        .into_keys()
        .collect();
    let [to, again] = targets;
    for (expected, target) in [(case.script, None), (case.database, Some(&to))] {
        if let Some(profile) = target {
            request.target = CopyTarget::Database {
                profile: Box::new(profile.clone()),
                production: false,
            };
        }
        let outcome = run_copy(&services, &request, &cancel, &events)
            .await
            .expect("copy");
        assert!(outcome.kept);
        let mut points: Vec<&str> = outcome.points.iter().map(|p| p.fallback()).collect();
        points.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(points, expected, "to a database: {}", target.is_some());
        assert_eq!(outcome.unapproved(), !points.is_empty());
        assert_eq!(outcome.acceptable.len(), points.len());
        for point in &points {
            let warnings = outcome.warnings.iter();
            assert_eq!(warnings.filter(|w| w.fallback() == *point).count(), 0);
        }
        if target.is_none() {
            // Every point can be accepted.
            request.plan.accepted = outcome.acceptable.clone();
            let outcome = run_copy(&services, &request, &cancel, &events)
                .await
                .expect("accepted");
            assert!(!outcome.unapproved(), "{:?}", outcome.points);
            assert_eq!(outcome.accepted.len(), case.script.len());
            request.plan.accepted.clear();
            let script = std::fs::read_to_string(&path).expect("script");
            for line in case.written {
                assert!(script.contains(line), "{line}\n{script}");
            }
            replay(&script, &again).await;
        }
        let mut db = Session::open(&source).await.expect("source");
        let mut copy = Session::open(target.unwrap_or(&again)).await.expect("copy");
        if source.database_type == DatabaseType::Postgres {
            // Definitions leave out the schemas on this path.
            let path = texts(&mut db, "SELECT current_setting('search_path')").await;
            copy.execute(&format!("SET search_path = {}", path[0]))
                .await
                .expect("path");
        }
        for label in parts::differences(&mut db, &mut copy, &tables)
            .await
            .expect("compare")
        {
            let name = label.rsplit(' ').next().expect("name");
            assert!(points.iter().any(|point| point.contains(name)), "{label}");
        }
        for table in &tables {
            let name = db.engine().table(table);
            let count = format!("SELECT COUNT(*) FROM {name}");
            assert_eq!(
                copy.count(&count).await.expect("copy"),
                db.count(&count).await.expect("source"),
                "{table}"
            );
        }
        for sql in case.run {
            for session in [&mut db, &mut copy] {
                session
                    .execute(sql)
                    .await
                    .unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
        }
        for sql in case.same {
            let expected = texts(&mut db, sql).await;
            assert!(!expected.is_empty(), "{sql}");
            assert_eq!(texts(&mut copy, sql).await, expected, "{sql}");
        }
    }
}

async fn told_on(server: Server, case: Told) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    static TURN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let turn = TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let names = ["src", "dst", "sql"].map(|name| format!("masked_copies_{tag}_t{turn}_{name}"));
    let all: Vec<&str> = names.iter().map(String::as_str).collect();
    rebuild(&server, &all, true).await;
    let [from, to, again] = names.each_ref().map(|name| profile(&server, name));
    told(from, [to, again], case).await;
    rebuild(&server, &all, false).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_copies_say_what_they_lack() {
    const VIEW: &str = "VIEW v: the definition holds values that were masked in dbo.ord.phone, dbo.ord.card_number, and was copied as it is.";
    const TRIGGER: &str = "TRIGGER tr_mail was left out of the copy because its code reaches another database or server.";
    const INDEX: &str = "dbo.ord: INDEX cs is missing from the copy or differs there.";
    told_on(MSSQL, Told {
        run: &[],
        same: &[],
        setup: &[
            "CREATE TABLE ord (id int NOT NULL PRIMARY KEY, cust int, phone bigint, card_number bigint, CONSTRAINT UQ_ord UNIQUE (cust))",
            "CREATE NONCLUSTERED COLUMNSTORE INDEX cs ON ord (cust)",
            "INSERT INTO ord VALUES (1, 1, 5551239999, 4111111111114444), (2024, 2, 5551238888, 4111111111115555)",
            "CREATE VIEW v AS SELECT id FROM ord WHERE phone = 5551239999 OR card_number = 4111111111114444",
            "CREATE VIEW cheap AS SELECT id FROM ord WHERE id = 1 OR id = 2024 OR cust > 1000000000",
            "CREATE VIEW cs AS SELECT name FROM msdb.dbo.sysjobs",
            "CREATE PROCEDURE keyed AS ALTER TABLE dbo.ord ADD CONSTRAINT [UQ_ord] UNIQUE (cust)",
            "CREATE TRIGGER tr_mail ON ord AFTER INSERT AS EXEC msdb.dbo.sp_send_dbmail @subject = 'x'",
        ],
        script: &[VIEW, TRIGGER, INDEX],
        database: &[VIEW, TRIGGER, INDEX],
        written: &["\nALTER TABLE [dbo].[ord] ADD CONSTRAINT [UQ_ord] UNIQUE NONCLUSTERED ([cust])"],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_checks_that_wait_for_the_rows() {
    let setup: &[&str] = &[
        "CREATE TABLE acust (id int NOT NULL PRIMARY KEY, size int)",
        "CREATE TABLE zcust (id int NOT NULL PRIMARY KEY, name varchar(40))",
        "INSERT INTO zcust VALUES (1, 'a')",
        "INSERT INTO acust VALUES (1, 5), (2, 6)",
        "CREATE FUNCTION dbo.has(@c int) RETURNS bit AS BEGIN RETURN CASE WHEN EXISTS (SELECT 1 FROM dbo.zcust WHERE id = @c) THEN 1 ELSE 0 END END",
        "ALTER TABLE acust WITH NOCHECK ADD CONSTRAINT ck_has CHECK (dbo.has(id) = 1)",
        "ALTER TABLE acust WITH NOCHECK ADD CONSTRAINT ck_old CHECK NOT FOR REPLICATION (size > 10)",
        "ALTER TABLE acust WITH NOCHECK ADD CONSTRAINT ck_kept CHECK (size > 1)",
    ];
    told_on(MSSQL, Told {
        run: &[],
        same: &[],
        setup,
        script: &[],
        database: &[
            "TABLE [dbo].[acust], CONSTRAINT [ck_has] was added WITH NOCHECK, because 1 copied rows break it.",
            "TABLE [dbo].[acust], CONSTRAINT [ck_old] was added WITH NOCHECK, because 2 copied rows break it.",
        ],
        written: &["ELSE ALTER TABLE [dbo].[acust] WITH CHECK ADD CONSTRAINT [ck_kept]"],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn an_ordinary_sql_server_database_gives_no_points() {
    told_on(MSSQL, Told {
        run: &[],
        same: &[],
        setup: &[
            "EXEC('CREATE SCHEMA sales')",
            "CREATE TYPE dbo.code FROM varchar(10) NOT NULL",
            "CREATE TABLE ord (id int IDENTITY(1,1) NOT NULL PRIMARY KEY, cust int, n int NOT NULL DEFAULT 2, dbl AS (n * 2) PERSISTED, password_state varchar(10) CHECK (password_state IN ('active', 'locked')), at datetime2 NOT NULL DEFAULT SYSDATETIME())",
            "CREATE TABLE sales.zcust (id int NOT NULL CONSTRAINT pk_z PRIMARY KEY, email varchar(60), phone bigint, code dbo.code, CONSTRAINT uq_code UNIQUE (code))",
            "ALTER TABLE ord ADD CONSTRAINT fk_cust FOREIGN KEY (cust) REFERENCES sales.zcust (id) ON DELETE CASCADE",
            "CREATE INDEX ix_ord ON ord (n DESC) INCLUDE (cust) WHERE n > 1",
            "INSERT INTO sales.zcust VALUES (1, 'jo@corp.test', 5551239999, 'a')",
            "INSERT INTO ord (cust, password_state) VALUES (1, 'active')",
            "CREATE FUNCTION dbo.has(@c int) RETURNS bit AS BEGIN RETURN CASE WHEN EXISTS (SELECT 1 FROM sales.zcust WHERE id = @c) THEN 1 ELSE 0 END END",
            "ALTER TABLE ord ADD CONSTRAINT ck_has CHECK (dbo.has(cust) = 1)",
            "CREATE VIEW sales.busy AS SELECT id FROM dbo.ord WHERE n > 1 AND password_state = 'active'",
            "CREATE PROCEDURE keyed AS ALTER TABLE dbo.ord ADD CONSTRAINT [ck_has] CHECK (cust > 0)",
            "CREATE TRIGGER tr_ord ON ord AFTER INSERT AS SET NOCOUNT ON",
        ],
        script: &[],
        database: &[],
        written: &[],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn an_ordinary_postgres_database_gives_no_points() {
    told_on(PG, Told {
        run: &[],
        same: &[],
        setup: &[
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET search_path = app, public', current_database()); END $$",
            "SET search_path = app, public",
            "CREATE SCHEMA app",
            "CREATE TYPE mood AS ENUM ('sad', 'ok')",
            "CREATE TABLE par (id int PRIMARY KEY, code varchar(10) NOT NULL CONSTRAINT uq_code UNIQUE, late int CONSTRAINT uq_late UNIQUE DEFERRABLE INITIALLY DEFERRED, r int4range, CONSTRAINT ex_r EXCLUDE USING gist (r WITH &&) DEFERRABLE, feels mood DEFAULT 'ok')",
            "CREATE TABLE kid (id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, par int, code varchar(10) DEFAULT 'a', password_state text CHECK (password_state = 'active'), n int DEFAULT 7 CHECK (n > 0), CONSTRAINT fk_late FOREIGN KEY (par) REFERENCES par(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED, CONSTRAINT fk_def FOREIGN KEY (code) REFERENCES par(code) DEFERRABLE)",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
            "CREATE TRIGGER tr_kid BEFORE INSERT ON kid FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE TABLE ev (id int, at date NOT NULL, par int REFERENCES par(id) DEFERRABLE, note text, PRIMARY KEY (id, at), CONSTRAINT uq_ev UNIQUE (at, id), CONSTRAINT ck_ev CHECK (id > 0)) PARTITION BY RANGE (at)",
            "CREATE TABLE ev_1 PARTITION OF ev FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')",
            "CREATE TABLE ev_2 PARTITION OF ev DEFAULT PARTITION BY LIST (id)",
            "CREATE TABLE ev_2_a PARTITION OF ev_2 DEFAULT",
            "ALTER TABLE ev_1 ADD CONSTRAINT ck_own CHECK (id < 1000), ALTER note SET DEFAULT 'one', ALTER note SET NOT NULL",
            "CREATE INDEX ix_ev ON ev (note)",
            "CREATE INDEX ix_own ON ev_1 (id DESC)",
            "CREATE TRIGGER tr_ev AFTER INSERT ON ev FOR EACH ROW EXECUTE FUNCTION f()",
            "INSERT INTO par VALUES (1, 'a', 1)",
            "INSERT INTO kid (par, password_state) VALUES (1, 'active')",
            "INSERT INTO ev VALUES (1, '2026-02-02', 1, 'x'), (2, '2025-02-02', 1, 'y')",
            "CREATE VIEW busy AS SELECT id FROM kid WHERE n > 1",
        ],
        script: &[],
        database: &[],
        written: &["DEFERRABLE INITIALLY DEFERRED"],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_code_with_originals_is_named() {
    const VIEW: &str = "VIEW public.v: the definition holds values that were masked in public.ord.phone, and was copied as it is.";
    const CODE: &str = "FUNCTION public.g: the definition holds values that were masked in public.ord.full_name, and was copied as it is.";
    told_on(PG, Told {
        run: &[],
        same: &[],
        setup: &[
            "CREATE TABLE ord (id int PRIMARY KEY, phone bigint, full_name text)",
            "INSERT INTO ord VALUES (1, 5551239999, 'Oddfellow'), (2024, 5551238888, 'Marchbanks')",
            "CREATE VIEW v AS SELECT id FROM ord WHERE phone = 5551239999",
            "CREATE VIEW cheap AS SELECT id FROM ord WHERE id = 1 OR id = 2024",
            "CREATE FUNCTION g() RETURNS text LANGUAGE sql AS $f$ SELECT E'it\\'s' || $q$Oddfellow$q$ $f$",
        ],
        script: &[VIEW, CODE],
        database: &[VIEW, CODE],
        written: &[],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_code_with_originals_is_named() {
    const VIEW: &str = "VIEW `v`: the definition holds values that were masked in ord.phone, ord.full_name, and was copied as it is.";
    const CODE: &str = "PROCEDURE `p`: the definition holds values that were masked in ord.full_name, and was copied as it is.";
    told_on(MYSQL, Told {
        run: &[],
        same: &[],
        setup: &[
            "CREATE TABLE ord (id int PRIMARY KEY, phone bigint, full_name varchar(40), d varchar(40))",
            "INSERT INTO ord VALUES (1, 5551239999, 'Oddfellow', 'x'), (2024, 5551238888, 'Marchbanks', 'y')",
            "CREATE VIEW v AS SELECT id FROM ord WHERE d = 'it\\'s' OR d = 'Oddfellow' OR phone = 5551239999",
            "CREATE VIEW cheap AS SELECT id FROM ord WHERE d = 'it\\'s' OR id = 2024",
            "CREATE PROCEDURE p() SELECT 'it\\'s' AS a, \"Marchbanks\" AS b",
        ],
        script: &[VIEW, CODE],
        database: &[VIEW, CODE],
        written: &[],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn an_ordinary_mysql_database_gives_no_points() {
    told_on(
        MYSQL,
        Told {
            run: &[],
            same: &[],
            setup: ORDINARY_MYSQL,
            script: &[],
            database: &[],
            written: &["'it\\'s'; END IF;", "\"it's\""],
        },
    )
    .await;
}

#[tokio::test]
async fn sqlite_code_with_originals_is_named() {
    let folder = tempfile::tempdir().expect("folder");
    let file = |name: &str| sqlite_file(&folder.path().join(name));
    const INDEX: &str = "INDEX ix_phone: the definition holds values that were masked in ord.phone, and was copied as it is.";
    const TABLE: &str = "TABLE notes: the definition holds values that were masked in ord.full_name, and was copied as it is.";
    told(file("source.db"), [file("copy.db"), file("again.db")], Told {
        run: &[],
        same: &[],
        setup: &[
            "CREATE TABLE ord (id INTEGER PRIMARY KEY, phone INTEGER, full_name TEXT)",
            "INSERT INTO ord VALUES (1, 5551239999, 'Oddfellow'), (2024, 5551238888, 'Marchbanks')",
            "CREATE INDEX ix_phone ON ord (id) WHERE phone <> 5551239999",
            "CREATE INDEX ix_cheap ON ord (id) WHERE id <> 2024",
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, who TEXT DEFAULT \"Marchbanks\")",
        ],
        script: &[INDEX, TABLE],
        database: &[INDEX, TABLE],
        written: &[],
    })
    .await;
}

#[tokio::test]
async fn an_ordinary_sqlite_database_gives_no_points() {
    let folder = tempfile::tempdir().expect("folder");
    let file = |name: &str| sqlite_file(&folder.path().join(name));
    told(file("source.db"), [file("copy.db"), file("again.db")], Told {
        run: &[],
        same: &[],
        setup: &[
            "CREATE TABLE \"Par\" (id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, \"email\" TEXT)",
            "CREATE TABLE kid (id INTEGER PRIMARY KEY, code TEXT REFERENCES par(code), password_state TEXT CHECK (password_state = 'active'), n INTEGER NOT NULL DEFAULT 7, CONSTRAINT ck_n CHECK (n > 0))",
            "CREATE INDEX ix_plain ON KID (n DESC)",
            "INSERT INTO par VALUES (1, 'a', 'jo@corp.test')",
            "INSERT INTO kid (code, password_state) VALUES ('a', 'active')",
            "CREATE TRIGGER tr_kid AFTER INSERT ON KID BEGIN SELECT 1; END",
            "CREATE VIEW busy AS SELECT id FROM kid WHERE n > 1",
        ],
        script: &[],
        database: &[],
        written: &[],
    })
    .await;
}

/// A procedure and a trigger under each mode, whose results depend on it.
const MODES: &[&str] = &[
    "CREATE TABLE log (kind varchar(10), v varchar(10))",
    "CREATE TABLE t_pipes (a varchar(10))",
    "CREATE TABLE t_ansi (a varchar(10))",
    "CREATE TABLE t_slash (a varchar(10))",
    "CREATE TABLE t_empty (a varchar(10))",
    "INSERT INTO t_ansi VALUES ('it''s \\\\')",
    "SET SESSION sql_mode = 'PIPES_AS_CONCAT'",
    "CREATE PROCEDURE p_pipes() INSERT INTO log VALUES ('pipes', 'a' || 'b')",
    "CREATE TRIGGER tr_pipes BEFORE INSERT ON t_pipes FOR EACH ROW SET NEW.a = 'a' || 'b'",
    "SET SESSION sql_mode = 'ANSI_QUOTES'",
    "CREATE PROCEDURE \"p_ansi\"() INSERT INTO \"log\" SELECT 'ansi', MAX(\"a\") FROM \"t_ansi\"",
    "CREATE TRIGGER \"tr_ansi\" BEFORE INSERT ON \"t_ansi\" FOR EACH ROW SET NEW.\"a\" = UPPER(NEW.\"a\")",
    "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'",
    "CREATE PROCEDURE p_slash() INSERT INTO log VALUES ('slash', 'a\\nb')",
    "CREATE TRIGGER tr_slash BEFORE INSERT ON t_slash FOR EACH ROW SET NEW.a = 'c\\td'",
    "SET SESSION sql_mode = ''",
    "CREATE PROCEDURE p_empty() INSERT INTO log VALUES ('empty', 'far too long for this')",
    "CREATE TRIGGER tr_empty BEFORE INSERT ON t_empty FOR EACH ROW SET NEW.a = 'far too long for this'",
];

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_code_keeps_its_own_mode() {
    told_on(MYSQL, Told {
        setup: MODES,
        script: &[],
        database: &[],
        written: &["\nSET SESSION sql_mode = '';\n", "PROCEDURE \"p_ansi\"()"],
        run: &[
            "CALL p_pipes()",
            "CALL p_ansi()",
            "CALL p_slash()",
            "CALL p_empty()",
            "INSERT INTO t_pipes VALUES ('x')",
            "INSERT INTO t_ansi VALUES ('x')",
            "INSERT INTO t_slash VALUES ('x')",
            "INSERT INTO t_empty VALUES ('x')",
        ],
        same: &[
            "SELECT CONCAT(kind, ' ', HEX(v)) FROM log ORDER BY 1",
            "SELECT CONCAT('t', HEX(a)) FROM t_pipes ORDER BY 1",
            "SELECT CONCAT('t', HEX(a)) FROM t_ansi ORDER BY 1",
            "SELECT CONCAT('t', HEX(a)) FROM t_slash ORDER BY 1",
            "SELECT CONCAT('t', HEX(a)) FROM t_empty ORDER BY 1",
            "SELECT CONCAT(ROUTINE_NAME, ' ', SQL_MODE) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE() ORDER BY 1",
            "SELECT CONCAT(TRIGGER_NAME, ' ', SQL_MODE) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() ORDER BY 1",
        ],
    })
    .await;
}

/// The target has a procedure of that name already, so its CREATE fails.
#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn a_mysql_routine_that_fails_leaves_no_mode_behind() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let names = ["masked_copies_mode_src", "masked_copies_mode_dst"];
    rebuild(&MYSQL, &names, true).await;
    let [from, to] = names.map(|name| profile(&MYSQL, name));
    let mut db = Session::open(&from).await.expect("source");
    for sql in MODES {
        db.execute(sql).await.expect(sql);
    }
    let mut copy = Session::open(&to).await.expect("copy");
    for name in ["p_slash", "p_empty"] {
        let sql = format!("CREATE PROCEDURE {name}() SELECT 1");
        copy.execute(&sql).await.expect("in the way");
    }
    let request = CopyRequest {
        source: from.clone(),
        plan: reviewed(&from).await,
        key: MaskKey::new("live parts secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(to),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("copy");
    // A routine stays a warning.
    assert!(
        outcome.kept && !outcome.unapproved(),
        "{:?}",
        outcome.points
    );
    let refused = outcome.warnings.iter().map(|warning| warning.fallback());
    assert_eq!(
        refused
            .filter(|text| text.contains("was not created"))
            .count(),
        2
    );
    let modes = "SELECT CONCAT(TRIGGER_NAME, ' ', SQL_MODE) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() ORDER BY 1";
    for sql in ["SELECT CONCAT('t', HEX(a)) FROM t_ansi", modes] {
        assert_eq!(texts(&mut copy, sql).await, texts(&mut db, sql).await);
    }
    rebuild(&MYSQL, &names, false).await;
}

const ORDINARY_MYSQL: &[&str] = &[
    "CREATE TABLE par (id int PRIMARY KEY, code varchar(10) NOT NULL, email varchar(60), UNIQUE KEY uq_par (code))",
    "CREATE TABLE kid (id int AUTO_INCREMENT PRIMARY KEY, code varchar(10), password_state varchar(10), n int NOT NULL DEFAULT 7, said varchar(40) DEFAULT 'it''s', dbl int AS (n * 2) STORED, KEY code (code), KEY ix_plain (n DESC), CONSTRAINT ck_n CHECK (n > 0), CONSTRAINT ck_state CHECK (password_state = 'active'), CONSTRAINT fk_kid FOREIGN KEY (code) REFERENCES par(code))",
    "INSERT INTO par VALUES (1, 'a', 'jo@corp.test')",
    "INSERT INTO kid (code, password_state) VALUES ('a', 'active')",
    "CREATE TRIGGER tr_b BEFORE INSERT ON kid FOR EACH ROW SET NEW.said = 'it\\'s; \"b\"'",
    "CREATE TRIGGER tr_a BEFORE INSERT ON kid FOR EACH ROW BEGIN IF NEW.said = 'a\\\\' THEN SET NEW.said = 'it\\'s'; END IF; END",
    "CREATE PROCEDURE p(IN x int, OUT y varchar(20)) BEGIN SET y = 'it\\'s'; SELECT \"it's\", x; END",
    "CREATE FUNCTION fn(x int) RETURNS varchar(20) DETERMINISTIC RETURN CONCAT('it\\'s ', x)",
    "CREATE VIEW busy AS SELECT id FROM kid WHERE said = 'it\\'s'",
];

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn an_ordinary_mariadb_database_gives_no_points() {
    told_on(
        MARIADB,
        Told {
            run: &[],
            same: &[],
            setup: ORDINARY_MYSQL,
            script: &[],
            database: &[],
            written: &[],
        },
    )
    .await;
}

/// MariaDB's default mode, and its own language. MariaDB and MySQL print only columns with a collation of
/// their own alike; any other text column is a point between the two.
const MARIADB_MODES: &[&str] = &[
    "ALTER DATABASE CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci",
    "CREATE TABLE log (kind varchar(10) COLLATE utf8mb4_bin, v varchar(10) COLLATE utf8mb4_bin)",
    "CREATE TABLE t (a varchar(10) COLLATE utf8mb4_bin)",
    "INSERT INTO t VALUES ('it''s')",
    "SET SESSION sql_mode = 'STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION'",
    "CREATE PROCEDURE p() INSERT INTO log VALUES ('default', 'it\\'s')",
    "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = CONCAT(NEW.a, '\\'')",
];
const ORACLE_MODE: &[&str] = &[
    "SET SESSION sql_mode = 'ORACLE'",
    "CREATE PROCEDURE p_oracle AS v varchar(10) := 'a' || 'b'; BEGIN INSERT INTO log VALUES ('oracle', v); END",
    "CREATE TRIGGER tr_oracle AFTER INSERT ON log FOR EACH ROW BEGIN NULL; END",
];
const RUN_MODES: &[&str] = &["CALL p()", "INSERT INTO t VALUES ('x')"];
const SAME_MODES: &[&str] = &[
    "SELECT CONCAT(kind, ' ', HEX(v)) FROM log ORDER BY 1",
    "SELECT CONCAT('t', HEX(a)) FROM t ORDER BY 1",
    // MySQL 8 does not know this part.
    "SELECT CONCAT(ROUTINE_NAME, ' ', REPLACE(SQL_MODE, 'NO_AUTO_CREATE_USER,', '')) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE() AND ROUTINE_NAME = 'p'",
    "SELECT CONCAT(TRIGGER_NAME, ' ', REPLACE(SQL_MODE, 'NO_AUTO_CREATE_USER,', '')) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() AND TRIGGER_NAME = 'tr'",
];

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn mariadb_code_keeps_its_own_mode() {
    let setup: Vec<&str> = MARIADB_MODES.iter().chain(ORACLE_MODE).copied().collect();
    told_on(
        MARIADB,
        Told {
            run: &["CALL p()", "CALL p_oracle()", "INSERT INTO t VALUES ('x')"],
            same: SAME_MODES,
            setup: setup.leak(),
            script: &[],
            database: &[],
            written: &["ORACLE"],
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB and SQLLY_MASKED_COPY_MYSQL"]
async fn mariadb_code_reaches_mysql() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (from, to) = (
        "masked_copies_cross_src",
        ["masked_copies_cross_dst", "masked_copies_cross_sql"],
    );
    rebuild(&MARIADB, &[from], true).await;
    rebuild(&MYSQL, &to, true).await;
    told(
        profile(&MARIADB, from),
        to.map(|name| profile(&MYSQL, name)),
        Told {
            run: RUN_MODES,
            same: SAME_MODES,
            setup: MARIADB_MODES,
            script: &[],
            database: &[],
            written: &[],
        },
    )
    .await;

    // MySQL does not know this language: the rest is copied, and both are named.
    let source = profile(&MARIADB, from);
    let mut db = Session::open(&source).await.expect("source");
    for sql in ORACLE_MODE {
        db.execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    rebuild(&MYSQL, &to, true).await;
    let request = CopyRequest {
        source: source.clone(),
        plan: reviewed(&source).await,
        key: MaskKey::new("live parts secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(profile(&MYSQL, to[0])),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let outcome = run_copy(&Services::new(), &request, &CopyCancel::default(), &events)
        .await
        .expect("copy");
    let points: Vec<&str> = outcome.points.iter().map(|p| p.fallback()).collect();
    assert_eq!(
        points,
        ["log: TRIGGER tr_oracle is missing from the copy or differs there."]
    );
    assert!(outcome.kept && outcome.unapproved());
    let refused: Vec<&str> = outcome
        .warnings
        .iter()
        .map(|warning| warning.fallback())
        .filter(|text| text.contains("was not created"))
        .collect();
    assert_eq!(refused.len(), 2, "{refused:?}");
    for (text, name) in refused.iter().zip(["p_oracle", "tr_oracle"]) {
        assert!(
            text.contains(name) && text.contains("sql_mode") && text.contains("ORACLE"),
            "{text}"
        );
    }
    rebuild(&MARIADB, &[from], false).await;
    rebuild(&MYSQL, &to, false).await;
}

/// Command-line clients read a script line by line. They drop a carriage
/// return, or on Windows add one, and sqlcmd reads it in the code page of
/// the machine.
async fn a_client_changes_no_value(server: Server, setup: &[&str], same: &[&str]) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    let names = ["src", "dst", "sql", "win"].map(|name| format!("masked_copies_{tag}_eol_{name}"));
    let all: Vec<&str> = names.iter().map(String::as_str).collect();
    rebuild(&server, &all, true).await;
    let [source, direct, unix, windows] = names.each_ref().map(|name| profile(&server, name));
    let mut db = Session::open(&source).await.expect("source");
    for sql in setup {
        db.execute(sql).await.expect(sql);
    }
    let folder = tempfile::tempdir().expect("folder");
    let path = folder.path().join("lines.sql");
    let mut plan = reviewed(&source).await;
    for rule in plan
        .tables
        .values_mut()
        .flat_map(|table| table.columns.values_mut())
    {
        *rule = ColumnRule::new(MaskKind::Keep);
    }
    let mut request = CopyRequest {
        source: source.clone(),
        plan,
        key: MaskKey::new("live parts secret 123").expect("key"),
        target: CopyTarget::Script {
            path: path.clone(),
            overwrite: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    };
    let (events, _keep) = unbounded_channel();
    let (services, cancel) = (Services::new(), CopyCancel::default());
    run_copy(&services, &request, &cancel, &events)
        .await
        .expect("script");
    let script = std::fs::read_to_string(&path).expect("script");
    if let Ok(keep) = std::env::var("SQLLY_MASKED_COPY_KEEP_SCRIPT") {
        std::fs::write(
            std::path::Path::new(&keep).join(format!("{tag}-eol.sql")),
            &script,
        )
        .expect("keep");
    }
    request.target = CopyTarget::Database {
        profile: Box::new(direct.clone()),
        production: false,
    };
    let outcome = run_copy(&services, &request, &cancel, &events)
        .await
        .expect("copy");
    let differ = |point: &&str| point.contains("differs there");
    let points = outcome.points.iter().map(|point| point.fallback());
    assert_eq!(points.filter(differ).collect::<Vec<_>>(), [""; 0]);

    let lines = script.replace("\r\n", "\n");
    // The other clients for Windows keep a line feed as it is.
    let sqlcmd = lines.replace('\n', "\r\n");
    let on_windows = if server.kind == DatabaseType::SqlServer {
        // Every byte read as a character of its own.
        let garbled: String = sqlcmd.bytes().map(char::from).collect();
        let mut target = Session::open(&windows).await.expect("target");
        let mut units = Vec::new();
        let mut splitter = sqlly_lang::sqllex::StreamSplitter::new(server.kind.family());
        splitter.push(&garbled, &mut units);
        let _ = splitter.finish(&mut units);
        let mut errors = 0;
        for unit in units {
            errors += usize::from(target.execute(&unit.text).await.is_err());
        }
        assert!(errors > 0, "the wrong code page is an error");
        let left = target
            .count("SELECT COUNT(*) FROM sys.tables")
            .await
            .expect("tables");
        assert_eq!(left, 0, "and nothing was written");
        &sqlcmd
    } else {
        &lines
    };
    replay(&lines, &unix).await;
    replay(on_windows, &windows).await;
    for target in [&direct, &unix, &windows] {
        let mut copy = Session::open(target).await.expect("copy");
        for sql in same {
            let expected = texts(&mut db, sql).await;
            assert!(!expected.is_empty(), "{sql}");
            let found = texts(&mut copy, sql).await;
            assert!(
                found == expected,
                "{:?} {sql}\n{:.300}\n{:.300}",
                target.database,
                found.join(" "),
                expected.join(" ")
            );
        }
    }
    if std::env::var_os("SQLLY_MASKED_COPY_KEEP").is_none() {
        rebuild(&server, &all, false).await;
    }
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_values_survive_a_command_line_client() {
    a_client_changes_no_value(
        MSSQL,
        &[
            "CREATE TABLE lines (id int NOT NULL PRIMARY KEY, line nvarchar(max), v varchar(200), c char(12), nt ntext, tx text, x xml)",
            "INSERT INTO lines (id, line) VALUES (1, N'it''s' + NCHAR(13) + NCHAR(10) + N'b'), (2, N'c' + NCHAR(10) + N'd'), (3, N'e' + NCHAR(13) + N'f'), (4, N'g' + NCHAR(26) + N'h'), (5, N'Jos' + NCHAR(233))",
            "INSERT INTO lines (id, line, nt, tx) SELECT 6, t, t, t FROM (SELECT REPLICATE(CAST(N'line ' + NCHAR(233) + NCHAR(13) + NCHAR(10) AS nvarchar(max)), 3000) AS t) AS long",
            "INSERT INTO lines (id, v, c, nt, tx, x) VALUES (7, 'a' + CHAR(13) + CHAR(10) + 'b', 'c' + CHAR(13) + 'd', N'e' + NCHAR(13) + NCHAR(10), 'f' + CHAR(10), N'<a>g&#13;' + NCHAR(10) + N'h</a>')",
            "CREATE TABLE [two\r\nlines] (id int NOT NULL PRIMARY KEY, [a\r\nb] nvarchar(20) CONSTRAINT [d\r\n1] DEFAULT N'p\r\nq', [c\nd] int, CONSTRAINT [k\r1] CHECK ([a\r\nb] <> N'x\r\ny'))",
            "INSERT INTO [two\r\nlines] (id) VALUES (1)",
        ],
        &[
            "SELECT CONVERT(varchar(max), CAST(line AS varbinary(max)), 2) FROM lines WHERE line IS NOT NULL ORDER BY id",
            "SELECT CONCAT_WS('/', CONVERT(varchar(max), CAST(v AS varbinary(max)), 2), CONVERT(varchar(max), CAST(c AS varbinary(max)), 2), CONVERT(varchar(max), CAST(CAST(nt AS nvarchar(max)) AS varbinary(max)), 2), CONVERT(varchar(max), CAST(CAST(tx AS varchar(max)) AS varbinary(max)), 2), CONVERT(varchar(max), CAST(CAST(x AS nvarchar(max)) AS varbinary(max)), 2)) FROM lines ORDER BY id",
            "SELECT CONVERT(varchar(max), CAST(name AS varbinary(max)), 2) FROM (SELECT name FROM sys.objects WHERE type IN ('U', 'C') UNION SELECT name FROM sys.columns WHERE object_id IN (SELECT object_id FROM sys.tables) UNION SELECT definition FROM sys.check_constraints UNION SELECT definition FROM sys.default_constraints) AS n ORDER BY 1",
            "SELECT CONVERT(varchar(max), CAST([a\r\nb] AS varbinary(max)), 2) FROM [two\r\nlines]",
        ],
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_values_survive_a_command_line_client() {
    a_client_changes_no_value(
        PG,
        &[
            "CREATE TABLE lines (id int PRIMARY KEY, line text, j jsonb, a text[], b bytea)",
            r"INSERT INTO lines (id, line) VALUES (1, E'it''s\r\nb'), (2, E'c\nd'), (3, E'e\rf\\r'), (4, E'g\x1Ah'), (5, 'José'), (6, repeat(E'line é\\\r\n', 5000))",
            r#"INSERT INTO lines VALUES (7, 'x', '{"k": "a\r\nb\\c"}', ARRAY[E'a\r\nb', E'c\\d"', E'e\rf'], '\x0d0a5c00')"#,
            "CREATE TABLE \"two\r\nlines\" (id int PRIMARY KEY, \"a\r\\\nb\" text DEFAULT E'p\\r\\n\\\\q', CONSTRAINT \"k\r1\" CHECK (\"a\r\\\nb\" <> E'x\\r\\ny'))",
            "INSERT INTO \"two\r\nlines\" (id) VALUES (1)",
        ],
        &[
            "SELECT encode(convert_to(line, 'UTF8'), 'hex') FROM lines ORDER BY id",
            "SELECT concat_ws('/', encode(convert_to(j::text, 'UTF8'), 'hex'), encode(convert_to(a::text, 'UTF8'), 'hex'), encode(b, 'hex')) FROM lines ORDER BY id",
            "SELECT encode(convert_to(n, 'UTF8'), 'hex') FROM (SELECT attname::text AS n FROM pg_attribute JOIN pg_class c ON c.oid = attrelid WHERE c.relnamespace = 'public'::regnamespace AND c.relkind = 'r' UNION SELECT relname::text FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind = 'r' UNION SELECT pg_get_constraintdef(oid) || conname FROM pg_constraint WHERE connamespace = 'public'::regnamespace AND contype = 'c' UNION SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef) AS names ORDER BY 1",
            "SELECT encode(convert_to(\"a\r\\\nb\", 'UTF8'), 'hex') FROM \"two\r\nlines\"",
        ],
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_values_survive_a_command_line_client() {
    a_client_changes_no_value(
        MYSQL,
        &[
            "CREATE TABLE `lines` (id int PRIMARY KEY, line mediumtext CHARACTER SET utf8mb4)",
            r"INSERT INTO `lines` VALUES (1, 'it''s\r\nb'), (2, 'c\nd'), (3, 'e\rf\\r'), (4, 'g\Zh'), (5, 'José'), (6, REPEAT('line é\\\r\n', 5000))",
            r"CREATE TABLE two (id int PRIMARY KEY, a varchar(20) DEFAULT 'p\r\n\\q', CONSTRAINT k CHECK (a <> 'x\r\ny'))",
            "INSERT INTO two (id) VALUES (1)",
        ],
        &[
            "SELECT HEX(line) FROM `lines` ORDER BY id",
            "SELECT HEX(a) FROM two",
            "SELECT HEX(CHECK_CLAUSE) FROM information_schema.CHECK_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE()",
            "SELECT HEX(COLUMN_DEFAULT) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND COLUMN_NAME = 'a'",
        ],
    )
    .await;
}

// Code typed on Windows: `\r\n` everywhere, comments where a body begins and
// ends, and another object right behind it.

const LOGGED: &str = "SELECT CONCAT(COUNT(*), '/', SUM(a)) FROM log";

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_code_typed_on_windows_is_copied() {
    told_on(MSSQL, Told {
        run: &["EXEC p", "INSERT INTO t VALUES (1)"],
        same: &[
            LOGGED,
            "SELECT REPLACE(definition, CHAR(13), '') FROM sys.sql_modules ORDER BY OBJECT_NAME(object_id)",
        ],
        setup: &[
            "CREATE TABLE log (a int)",
            "CREATE TABLE t (id int)",
            "-- header\r\nCREATE PROCEDURE p AS\r\n--\r\n-- before begin\r\nBEGIN\r\n    INSERT INTO log VALUES (1);\r\n    --\r\n    INSERT INTO log VALUES (2);\r\n-- before end\r\nEND;",
            "CREATE TRIGGER tr ON t AFTER INSERT AS\r\n--\r\nBEGIN\r\n    INSERT INTO log VALUES (3);\r\n    INSERT INTO log VALUES (4);\r\n--\r\nEND;",
            "CREATE VIEW v AS\r\n--\r\nSELECT id FROM t",
        ],
        script: &[],
        database: &[],
        written: &["CREATE PROCEDURE p AS"],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_code_typed_on_windows_is_copied() {
    told_on(PG, Told {
        run: &["SELECT p()", "INSERT INTO t VALUES (1)"],
        same: &[
            LOGGED,
            "SELECT one()::text",
            "SELECT replace(pg_get_functiondef(oid), E'\r', '') FROM pg_proc WHERE pronamespace = 'public'::regnamespace ORDER BY proname",
        ],
        setup: &[
            "CREATE TABLE log (a int)",
            "CREATE TABLE t (id int)",
            "CREATE FUNCTION one() RETURNS int LANGUAGE sql\r\nBEGIN ATOMIC\r\n--\r\n    SELECT 1;\r\n    SELECT CASE WHEN true THEN 2 END;\r\n-- before end\r\nEND;",
            "CREATE FUNCTION p() RETURNS void LANGUAGE plpgsql AS $$\r\n--\r\n-- before begin\r\nBEGIN\r\n    INSERT INTO log VALUES (1);\r\n    --\r\n    INSERT INTO log VALUES (2);\r\n-- before end\r\nEND;\r\n$$",
            "CREATE FUNCTION changed() RETURNS trigger LANGUAGE plpgsql AS $$\r\nBEGIN\r\n    INSERT INTO log VALUES (3);\r\n    RETURN NEW;\r\n--\r\nEND;\r\n$$",
            "CREATE TRIGGER tr AFTER INSERT ON t\r\n--\r\nFOR EACH ROW EXECUTE FUNCTION changed()",
            "CREATE VIEW v AS\r\n--\r\nSELECT id, one() AS n FROM t",
        ],
        script: &[],
        database: &[],
        written: &["BEGIN ATOMIC"],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_code_typed_on_windows_is_copied() {
    told_on(MYSQL, WINDOWS_MYSQL).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn mariadb_code_typed_on_windows_is_copied() {
    told_on(MARIADB, WINDOWS_MYSQL).await;
}

const WINDOWS_MYSQL: Told = Told {
    run: &["CALL p()", "INSERT INTO t VALUES (1)"],
    same: &[
        LOGGED,
        "SELECT REPLACE(ROUTINE_DEFINITION, '\\r', '') FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE()",
        "SELECT REPLACE(ACTION_STATEMENT, '\\r', '') FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()",
    ],
    setup: &[
        "ALTER DATABASE CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci",
        "CREATE TABLE log (a int)",
        "CREATE TABLE t (id int)",
        "CREATE PROCEDURE p()\r\n--\r\n-- before begin\r\nBEGIN\r\n    INSERT INTO log VALUES (1);\r\n    --\r\n    INSERT INTO log VALUES (2);\r\n-- before end\r\nEND;",
        "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW\r\n--\r\nBEGIN\r\n    INSERT INTO log VALUES (3);\r\n    INSERT INTO log VALUES (4);\r\n-- before end\r\nEND;",
        "CREATE VIEW v AS\r\n--\r\nSELECT id FROM t",
    ],
    script: &[],
    database: &[],
    written: &["DELIMITER $$"],
};

#[tokio::test]
async fn sqlite_code_typed_on_windows_is_copied() {
    let folder = tempfile::tempdir().expect("folder");
    let file = |name: &str| sqlite_file(&folder.path().join(name));
    told(file("source.db"), [file("copy.db"), file("again.db")], Told {
        run: &["INSERT INTO t VALUES (1)"],
        same: &[
            LOGGED,
            "SELECT hex(sql) FROM sqlite_master WHERE type IN ('trigger', 'view') ORDER BY name",
        ],
        setup: &[
            "CREATE TABLE log (a int)",
            "CREATE TABLE t (id int)",
            "CREATE\r\nTRIGGER tr AFTER INSERT ON t\r\n--\r\n-- before begin\r\nBEGIN\r\n    INSERT INTO log VALUES (1);\r\n    --\r\n    INSERT INTO log VALUES (2);\r\n-- before end\r\nEND;",
            "CREATE VIEW v AS\r\n--\r\nSELECT id FROM t",
        ],
        script: &[],
        database: &[],
        written: &["TRIGGER tr"],
    })
    .await;
}

/// Passes statements on, but the answer to one of them ends early, before any
/// row of it has come.
struct CutQueries {
    whole: std::sync::Arc<dyn QueryExecutor>,
    cut: usize,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl QueryExecutor for CutQueries {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> sqlly_core::StudioResult<QueryHandle> {
        let handle = self
            .whole
            .execute_full_values(profile, None, sql, row_buffer)
            .await?;
        let at = self
            .asked
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if at != self.cut {
            return Ok(handle);
        }
        let (sender, events) = tokio::sync::mpsc::channel(1);
        // A producer that dies says so, or just goes away.
        if at.is_multiple_of(2) {
            sender.send(QueryEvent::Cancelled).await.expect("room");
        }
        Ok(QueryHandle {
            task_id: handle.task_id,
            events,
        })
    }

    async fn cancel(&self, task_id: &str) -> sqlly_core::StudioResult<()> {
        self.whole.cancel(task_id).await
    }
}

/// Cuts off one catalog read after the other. Each time the copy has to stop,
/// or say more than a whole one does. Only a read that takes nothing away,
/// neither from the copy nor from what is said about it, may go unnoticed.
async fn no_cut_read_passes_for_nothing(
    source: ConnectionProfile,
    target: impl AsyncFn(usize) -> ConnectionProfile,
    objects: &str,
) {
    let plan = reviewed(&source).await;
    let copy = async |cut: usize, target: &ConnectionProfile| {
        let mut services = Services::new();
        let queries = std::sync::Arc::new(CutQueries {
            whole: services.queries.clone(),
            cut,
            asked: Default::default(),
        });
        services.metadata = std::sync::Arc::new(DefaultMetadataService::new(queries.clone()));
        services.queries = queries.clone();
        let request = CopyRequest {
            source: source.clone(),
            plan: plan.clone(),
            key: MaskKey::new("live test secret 123").expect("key"),
            target: CopyTarget::Database {
                profile: Box::new(target.clone()),
                production: false,
            },
            create_structure: true,
            replace_rows: false,
            undo_on_leak: true,
        };
        let (events, _keep) = unbounded_channel();
        let outcome = run_copy(&services, &request, &CopyCancel::default(), &events).await;
        let asked = queries.asked.load(std::sync::atomic::Ordering::Relaxed);
        let said = outcome.map(|outcome| {
            let lines = outcome.warnings.iter().chain(&outcome.points);
            lines
                .map(|line| line.fallback().to_string())
                .collect::<std::collections::BTreeSet<_>>()
        });
        (said, asked)
    };
    let made = async |target: &ConnectionProfile| {
        texts(&mut Session::open(target).await.expect("copy"), objects).await
    };

    let whole = target(usize::MAX).await;
    let (said, reads) = copy(usize::MAX, &whole).await;
    let said = said.expect("a whole copy");
    let whole = made(&whole).await;
    assert!(reads > 3 && !whole.is_empty(), "{reads} reads, {whole:?}");
    let mut noticed = 0;
    for cut in 0..reads {
        let target = target(cut).await;
        let Ok(now) = copy(cut, &target).await.0 else {
            noticed += 1;
            continue;
        };
        if now.difference(&said).next().is_some() {
            noticed += 1;
            continue;
        }
        assert_eq!(now, said, "read {cut} of {reads} was cut off");
        assert_eq!(made(&target).await, whole, "read {cut} of {reads}");
    }
    assert!(noticed > 3, "{noticed} of {reads}");
}

#[tokio::test]
async fn sqlite_catalog_reads_that_stop_early_are_noticed() {
    let folder = tempfile::tempdir().expect("folder");
    let path = folder.path().join("source.db");
    rusqlite::Connection::open(&path)
        .and_then(|db| {
            db.execute_batch(
                "CREATE TABLE par (id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE);
                 CREATE TABLE kid (id INTEGER PRIMARY KEY, code TEXT REFERENCES par(code), n INTEGER);
                 CREATE INDEX ix_kid ON kid (n);
                 CREATE VIEW busy AS SELECT id FROM kid WHERE n > 1;
                 CREATE TRIGGER tr_kid AFTER INSERT ON kid BEGIN SELECT 1; END;
                 INSERT INTO par VALUES (1, 'a');
                 INSERT INTO kid VALUES (1, 'a', 2);",
            )
        })
        .expect("source");
    no_cut_read_passes_for_nothing(
        sqlite_file(&path),
        async |cut| sqlite_file(&folder.path().join(format!("copy-{cut}.db"))),
        "SELECT type || ' ' || name FROM sqlite_master ORDER BY 1",
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_catalog_reads_that_stop_early_are_noticed() {
    const NAMES: [&str; 2] = ["masked_copies_cut_from", "masked_copies_cut_to"];
    let (source, copy) = (profile(&MYSQL, NAMES[0]), profile(&MYSQL, NAMES[1]));
    rebuild(&MYSQL, &NAMES, true).await;
    let mut session = Session::open(&source).await.expect("source");
    for sql in [
        "CREATE TABLE par (id int PRIMARY KEY, code varchar(20) NOT NULL UNIQUE)",
        "CREATE TABLE kid (id int PRIMARY KEY, code varchar(20), n int, KEY ix_kid (n), FOREIGN KEY (code) REFERENCES par(code))",
        "CREATE VIEW busy AS SELECT id FROM kid WHERE n > 1",
        "CREATE TRIGGER tr_kid BEFORE INSERT ON kid FOR EACH ROW SET NEW.n = NEW.n",
        "CREATE PROCEDURE p() SELECT 1",
        "CREATE EVENT nightly ON SCHEDULE EVERY 1 DAY STARTS '2099-01-01' DO DELETE FROM kid",
        "INSERT INTO par VALUES (1, 'a')",
        "INSERT INTO kid VALUES (1, 'a', 2)",
    ] {
        session.execute(sql).await.expect(sql);
    }
    no_cut_read_passes_for_nothing(
        source,
        async |_| {
            rebuild(&MYSQL, &NAMES[1..], true).await;
            copy.clone()
        },
        "SELECT * FROM (SELECT CONVERT(CONCAT('table ', table_name, ' ', table_type) USING utf8mb4) AS made FROM information_schema.tables WHERE table_schema = DATABASE() UNION ALL SELECT CONVERT(CONCAT('trigger ', trigger_name) USING utf8mb4) FROM information_schema.triggers WHERE trigger_schema = DATABASE() UNION ALL SELECT CONVERT(CONCAT('routine ', routine_name) USING utf8mb4) FROM information_schema.routines WHERE routine_schema = DATABASE()) everything ORDER BY made",
    )
    .await;
    drop(session);
    rebuild(&MYSQL, &NAMES, false).await;
}

fn request_of(source: ConnectionProfile, plan: CopyPlan, to: &ConnectionProfile) -> CopyRequest {
    CopyRequest {
        source,
        plan,
        key: MaskKey::new("live sight secret 123").expect("key"),
        target: CopyTarget::Database {
            profile: Box::new(to.clone()),
            production: false,
        },
        create_structure: true,
        replace_rows: false,
        undo_on_leak: true,
    }
}

async fn run(request: &CopyRequest) -> sqlly_core::StudioResult<CopyOutcome> {
    let (events, _keep) = unbounded_channel();
    run_copy(&Services::new(), request, &CopyCancel::default(), &events).await
}

/// Boxed: a debug build keeps room on the stack for every call in a test, and
/// a test thread has 2 MB.
async fn run_all(profile: &ConnectionProfile, statements: &[&str]) {
    Box::pin(async {
        let mut db = Session::open(profile).await.expect("open");
        for sql in statements {
            db.execute(sql)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    })
    .await;
}

/// The keys of messages, without the common start.
fn keys(messages: &[sqlly_core::DisplayMessage]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|m| m.key()?.strip_prefix("services.masked_copy."))
        .collect()
}

/// `error` is this message, and names all of `names`.
fn says(error: &StudioError, key: &str, names: &[&str]) {
    let StudioError::QueryExecutionMessage(message) = error else {
        panic!("{error}");
    };
    let text = message.fallback();
    assert!(
        message.key() == Some(format!("services.masked_copy.{key}").as_str()),
        "{key}: {:?} {text}",
        message.key()
    );
    for name in names {
        assert!(text.contains(name), "{name}: {text}");
    }
}

/// Foreign keys with a computed column in them, on a table with a key and on
/// one without: `tenant` is computed from `region`.
async fn computed_foreign_keys(source: ConnectionProfile, targets: [ConnectionProfile; 2]) {
    const ROWS: &str = "(1, 10, 1), (2, 20, 1), (3, 10, NULL), (4, 11, 2)";
    let engine = source.database_type;
    let stored = match engine {
        DatabaseType::SqlServer => "tenant AS (region / 10) PERSISTED",
        DatabaseType::MySql => "tenant int GENERATED ALWAYS AS (region DIV 10) STORED",
        _ => "tenant int GENERATED ALWAYS AS (region / 10) STORED",
    };
    let mut setup = vec![
        "CREATE TABLE shops (tenant int NOT NULL, id int NOT NULL, PRIMARY KEY (tenant, id))"
            .to_string(),
        "INSERT INTO shops VALUES (1, 1), (1, 2), (2, 1)".to_string(),
    ];
    for (table, key) in [("keyed", "PRIMARY KEY"), ("keyless", "")] {
        setup.push(format!(
            "CREATE TABLE {table} (id int NOT NULL {key}, region int NOT NULL, {stored}, shop int NULL, CONSTRAINT fk_{table} FOREIGN KEY (tenant, shop) REFERENCES shops (tenant, id))"
        ));
        setup.push(format!(
            "INSERT INTO {table} (id, region, shop) VALUES {ROWS}"
        ));
    }
    let (before, after): (&[&str], &[&str]) = match engine {
        DatabaseType::SqlServer => (
            &[
                "ALTER TABLE keyed NOCHECK CONSTRAINT fk_keyed",
                "ALTER TABLE keyless NOCHECK CONSTRAINT fk_keyless",
            ],
            &[
                "ALTER TABLE keyed CHECK CONSTRAINT fk_keyed",
                "ALTER TABLE keyless CHECK CONSTRAINT fk_keyless",
            ],
        ),
        DatabaseType::MySql => (&["SET FOREIGN_KEY_CHECKS = 0"], &[]),
        DatabaseType::Postgres => (&["SET session_replication_role = replica"], &[]),
        _ => (&["PRAGMA foreign_keys = OFF"], &[]),
    };
    setup.extend(before.iter().map(ToString::to_string));
    for table in ["keyed", "keyless"] {
        setup.push(format!(
            "INSERT INTO {table} (id, region, shop) VALUES (5, 10, 99)"
        ));
    }
    setup.extend(after.iter().map(ToString::to_string));
    run_all(
        &source,
        &setup.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;

    for (ignore, to) in [false, true].into_iter().zip(&targets) {
        let mut plan = reviewed(&source).await;
        for table in plan.tables.values_mut() {
            for rule in table.columns.values_mut() {
                *rule = ColumnRule::new(MaskKind::Keep);
            }
        }
        if ignore {
            let schema = load_schema(&source).await.expect("schema");
            plan.ignore_relationships = schema.relationships.iter().map(|r| r.key()).collect();
        }
        let request = request_of(source.clone(), plan, to);
        let outcome = run(&request).await.expect("copy");
        assert!(outcome.kept);
        let nulled = outcome
            .warnings
            .iter()
            .filter(|w| w.fallback().contains(" 1 references"));
        assert_eq!(nulled.count(), 2, "{:?}", outcome.warnings);
        let mut copy = Session::open(to).await.expect("copy");
        for table in ["keyed", "keyless"] {
            let rows = copy
                .query(&format!("SELECT id, tenant, shop FROM {table} ORDER BY id"))
                .await
                .expect("rows");
            let rows: Vec<Vec<Option<i64>>> = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| match value {
                            CellValue::I64(number) => Some(*number),
                            CellValue::String(text) => Some(text.parse().expect("number")),
                            CellValue::Null => None,
                            other => panic!("{other:?}"),
                        })
                        .collect()
                })
                .collect();
            let row = |id, tenant, shop| vec![Some(id), Some(tenant), shop];
            assert_eq!(
                rows,
                [
                    row(1, 1, Some(1)),
                    row(2, 2, Some(1)),
                    row(3, 1, None),
                    row(4, 1, Some(2)),
                    // Its shop does not exist.
                    row(5, 1, None),
                ],
                "{table}, ignored: {ignore}"
            );
        }
    }
}

async fn on_new_databases<F: Future<Output = ()>>(
    server: Server,
    name: &str,
    test: impl FnOnce(ConnectionProfile, [ConnectionProfile; 2]) -> F,
) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tag = format!("{:?}", server.kind).to_lowercase();
    let names = ["src", "dst", "two"].map(|part| format!("masked_copies_{tag}_{name}_{part}"));
    let all: Vec<&str> = names.iter().map(String::as_str).collect();
    Box::pin(rebuild(&server, &all, true)).await;
    let [from, to, two] = names.each_ref().map(|name| profile(&server, name));
    Box::pin(test(from, [to, two])).await;
    Box::pin(rebuild(&server, &all, false)).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_computed_foreign_keys_stay() {
    on_new_databases(MSSQL, "computed", computed_foreign_keys).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_computed_foreign_keys_stay() {
    on_new_databases(PG, "computed", computed_foreign_keys).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_computed_foreign_keys_stay() {
    on_new_databases(MYSQL, "computed", computed_foreign_keys).await;
}

#[tokio::test]
async fn sqlite_computed_foreign_keys_stay() {
    let folder = tempfile::tempdir().expect("folder");
    let [from, to, two] = ["from.db", "to.db", "two.db"].map(|name| {
        let path = folder.path().join(name);
        rusqlite::Connection::open(&path)
            .and_then(|db| db.execute_batch("VACUUM"))
            .expect("an empty database");
        sqlite_file(&path)
    });
    computed_foreign_keys(from, [to, two]).await;
}

const PEOPLE: &str = "INSERT INTO people VALUES (1, 1, 'Anna Bergqvist'), (2, 2, 'Bruno Castellan'), (3, 2, 'Carla Dominguez')";

/// Row-level security of PostgreSQL, from every side.
async fn postgres_rows_hidden(source: ConnectionProfile, [to, two]: [ConnectionProfile; 2]) {
    const TABLE: &str = "CREATE TABLE people (id int PRIMARY KEY, tenant int, full_name text)";
    const RULES: [&str; 2] = [
        "ALTER TABLE people ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON people USING (tenant = 1)",
    ];
    let role = |profile: &ConnectionProfile, role: &str| {
        let mut profile = profile.clone();
        profile.startup_sql = Some(format!("SET ROLE masked_copies_{role}"));
        profile
    };
    run_all(
        &source,
        &[
            "DO $$ BEGIN CREATE ROLE masked_copies_reader; EXCEPTION WHEN duplicate_object THEN NULL; END $$",
            "DO $$ BEGIN CREATE ROLE masked_copies_owner; EXCEPTION WHEN duplicate_object THEN NULL; END $$",
            "DO $$ BEGIN CREATE ROLE masked_copies_exempt BYPASSRLS; EXCEPTION WHEN duplicate_object THEN NULL; END $$",
            TABLE,
            RULES[0],
            RULES[1],
            PEOPLE,
            "ALTER TABLE people OWNER TO masked_copies_owner",
            "GRANT SELECT ON people TO masked_copies_reader, masked_copies_exempt",
            "CREATE TABLE plain (id int PRIMARY KEY)",
            "INSERT INTO plain VALUES (7)",
            "GRANT SELECT ON plain TO masked_copies_reader, masked_copies_owner, masked_copies_exempt",
        ],
    )
    .await;
    for profile in [&to, &two] {
        run_all(profile, &[TABLE, "CREATE TABLE plain (id int PRIMARY KEY)"]).await;
    }
    let plan = reviewed(&source).await;
    assert_eq!(plan.tables["public.people"].rows, RowMode::All);
    let mut request = request_of(role(&source, "reader"), plan.clone(), &to);
    request.create_structure = false;
    let refused = |error: &StudioError| says(error, "problems.rows_hidden", &["public.people"]);

    refused(&run(&request).await.expect_err("rows are hidden"));
    let (events, _keep) = unbounded_channel();
    let cancel = CopyCancel::default();
    refused(
        &count_rows(&request.source, &plan, &cancel, &events)
            .await
            .expect_err("rows are hidden"),
    );
    refused(
        &preview(&request.source, &plan, &request.key, "public.people", 5)
            .await
            .expect_err("rows are hidden"),
    );
    preview(&request.source, &plan, &request.key, "public.plain", 5)
        .await
        .expect("this table hides nothing");
    // Planning still works, and says so.
    let found = inspect(&request.source, &cancel).await.expect("inspect");
    let problems = plan.check(&found.schema, None);
    assert!(
        problems.iter().any(|p| p.severity == Severity::Block
            && p.message.key() == Some("services.masked_copy.problems.rows_hidden")),
        "{problems:?}"
    );
    // Even a policy made after the check would not be passed over.
    let mut reader = Session::open(&request.source).await.expect("reader");
    assert!(reader.query("SELECT id FROM people").await.is_err());
    drop(reader);

    // The table is left out: nothing to say.
    let mut without = plan.clone();
    without
        .tables
        .get_mut("public.people")
        .expect("people")
        .rows = RowMode::None;
    let partly = CopyRequest {
        plan: without,
        ..request_of(role(&source, "reader"), plan.clone(), &two)
    };
    let outcome = run(&CopyRequest {
        create_structure: false,
        ..partly
    })
    .await
    .expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);

    // Who sees every row is not asked anything.
    for name in ["owner", "exempt"] {
        request.source = role(&source, name);
        request.replace_rows = true;
        let outcome = run(&request)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(outcome.is_clean(), "{name}: {:?}", outcome.points);
        assert_eq!(outcome.rows, 4, "{name}");
        // A plan that was fine for them does not let the reader through.
        assert!(outcome.acceptable.is_empty(), "{:?}", outcome.acceptable);
        request.source = role(&source, "reader");
        refused(&run(&request).await.expect_err("rows are hidden"));
    }
    // An owner is held to a forced policy too.
    run_all(&source, &["ALTER TABLE people FORCE ROW LEVEL SECURITY"]).await;
    request.source = role(&source, "owner");
    refused(&run(&request).await.expect_err("forced"));

    // A target that only looks empty.
    request.source = source.clone();
    request.replace_rows = false;
    run_all(
        &to,
        &[
            "DELETE FROM people WHERE tenant = 1",
            "DELETE FROM plain",
            RULES[0],
            RULES[1],
            "GRANT ALL ON people, plain TO masked_copies_reader",
        ],
    )
    .await;
    request.target = CopyTarget::Database {
        profile: Box::new(role(&to, "reader")),
        production: false,
    };
    says(
        &run(&request).await.expect_err("the target hides rows"),
        "errors.target_rows_hidden",
        &["public.people"],
    );
    // Rows of a table outside the plan that refer to the deleted ones.
    run_all(
        &to,
        &[
            "ALTER TABLE people DISABLE ROW LEVEL SECURITY",
            "CREATE TABLE extra (id int REFERENCES people ON DELETE CASCADE)",
            "INSERT INTO extra VALUES (2)",
            "ALTER TABLE extra ENABLE ROW LEVEL SECURITY",
            "GRANT ALL ON extra TO masked_copies_reader",
        ],
    )
    .await;
    request.replace_rows = true;
    says(
        &run(&request).await.expect_err("hidden rows would go"),
        "errors.target_rows_hidden",
        &["public.extra"],
    );
    let mut target = Session::open(&to).await.expect("target");
    assert_eq!(
        target.count("SELECT count(*) FROM extra").await.expect("n"),
        1
    );
    assert_eq!(
        target
            .count("SELECT count(*) FROM people")
            .await
            .expect("n"),
        2
    );
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_hidden_rows_stop_a_copy() {
    on_new_databases(PG, "sight", postgres_rows_hidden).await;
    let mut home = Session::open(&profile(&PG, PG.home)).await.expect("home");
    for name in ["reader", "owner", "exempt"] {
        home.execute(&format!("DROP ROLE masked_copies_{name}"))
            .await
            .expect("drop role");
    }
}

/// Dynamic data masking and security policies of SQL Server.
async fn sql_server_hides(source: ConnectionProfile, [to, two]: [ConnectionProfile; 2]) {
    const TABLES: [&str; 2] = [
        "CREATE TABLE people (id int PRIMARY KEY, tenant int, full_name nvarchar(80), email nvarchar(80) MASKED WITH (FUNCTION = 'email()'))",
        "CREATE TABLE cards (code nvarchar(20) MASKED WITH (FUNCTION = 'default()') NOT NULL PRIMARY KEY, n int)",
    ];
    const READER: [&str; 2] = [
        "CREATE USER reader WITHOUT LOGIN",
        "ALTER ROLE db_datareader ADD MEMBER reader",
    ];
    const FILTER: [&str; 2] = [
        "CREATE FUNCTION dbo.seen(@tenant int) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE @tenant = 1 OR USER_NAME() = 'dbo'",
        "CREATE SECURITY POLICY dbo.own ADD FILTER PREDICATE dbo.seen(tenant) ON dbo.people",
    ];
    let reader = |profile: &ConnectionProfile| {
        let mut profile = profile.clone();
        profile.startup_sql = Some("EXECUTE AS USER = 'reader'".into());
        profile
    };
    run_all(&source, &TABLES).await;
    run_all(&source, &READER).await;
    run_all(
        &source,
        &[
            "INSERT INTO people VALUES (1, 1, 'Anna Bergqvist', 'anna@corp.test'), (2, 2, 'Bruno Castellan', 'bruno@corp.test')",
            "INSERT INTO cards VALUES ('card-one', 1), ('card-two', 2)",
        ],
    )
    .await;
    for profile in [&to, &two] {
        run_all(profile, &TABLES).await;
        run_all(profile, &READER).await;
        run_all(
            profile,
            &[
                "ALTER ROLE db_datawriter ADD MEMBER reader",
                "GRANT ALTER ON SCHEMA::dbo TO reader",
            ],
        )
        .await;
    }
    let mut plan = reviewed(&source).await;
    let mut request = request_of(reader(&source), plan.clone(), &to);
    request.create_structure = false;
    request.replace_rows = true;
    says(
        &run(&request).await.expect_err("values are masked"),
        "problems.values_hidden",
        &["dbo.people.email", "dbo.cards.code"],
    );
    // A replaced value is not read, but a key finds the rows.
    let set = |plan: &mut CopyPlan, table: &str, column: &str| {
        let columns = &mut plan.tables.get_mut(table).expect("table").columns;
        columns.insert(column.into(), ColumnRule::new(MaskKind::Null));
    };
    set(&mut plan, "dbo.people", "email");
    request.plan = plan.clone();
    let error = run(&request).await.expect_err("the key is masked");
    says(&error, "problems.values_hidden", &["dbo.cards.code"]);
    assert!(!error.to_string().contains("email"), "{error}");
    plan.tables.get_mut("dbo.cards").expect("cards").rows = RowMode::None;
    request.plan = plan.clone();

    // This login sees no policies, so it is a point, which can be accepted.
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["problems.hiding_unknown"]);
    assert!(outcome.unapproved());
    request.plan.accepted = outcome.acceptable;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);
    assert_eq!(keys(&outcome.accepted), ["problems.hiding_unknown"]);
    request.plan.accepted.clear();
    let mut copy = Session::open(&to).await.expect("copy");
    assert_eq!(
        copy.count("SELECT COUNT(*) FROM people WHERE email IS NULL")
            .await
            .expect("count"),
        2
    );
    drop(copy);
    run_all(&source, &["GRANT VIEW DEFINITION TO reader"]).await;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);

    // With the right to see the values there is nothing to stop.
    run_all(&source, &["GRANT UNMASK TO reader"]).await;
    request.plan = reviewed(&source).await;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);

    // A right to the whole database, and one column taken out of it.
    run_all(&source, &["DENY UNMASK ON dbo.people(email) TO reader"]).await;
    let error = run(&request).await.expect_err("one column is denied");
    says(&error, "problems.values_hidden", &["dbo.people.email"]);
    assert!(!error.to_string().contains("cards"), "{error}");
    run_all(&source, &["REVOKE UNMASK ON dbo.people(email) TO reader"]).await;

    // A policy that filters is a point for everybody, until it changes.
    run_all(&source, &FILTER).await;
    for profile in [&source, &reader(&source)] {
        request.source = profile.clone();
        let outcome = run(&request).await.expect("copy");
        assert_eq!(keys(&outcome.points), ["problems.row_policy"]);
        assert!(outcome.points[0].fallback().contains("dbo.people"));
        assert!(outcome.unapproved());
        assert!(!keys(&outcome.warnings).contains(&"problems.row_policy"));
        request.plan.accepted = outcome.acceptable;
        let outcome = run(&request).await.expect("copy");
        assert!(outcome.is_clean(), "{:?}", outcome.points);
        request.plan.accepted.clear();
    }
    let outcome = run(&request).await.expect("copy");
    request.plan.accepted = outcome.acceptable;
    run_all(
        &source,
        &["ALTER SECURITY POLICY dbo.own ALTER FILTER PREDICATE dbo.seen(id) ON dbo.people"],
    )
    .await;
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["problems.row_policy"]);
    run_all(
        &source,
        &["ALTER SECURITY POLICY dbo.own WITH (STATE = OFF)"],
    )
    .await;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);

    // The target: values it masks, and rows it may hide.
    request.source = source.clone();
    request.plan.accepted.clear();
    request.replace_rows = false;
    let target = |profile: ConnectionProfile| CopyTarget::Database {
        profile: Box::new(profile),
        production: false,
    };
    request.target = target(reader(&two));
    says(
        &run(&request).await.expect_err("the check would be blind"),
        "errors.target_values_hidden",
        &["dbo.people.email", "dbo.cards.code"],
    );
    run_all(&two, &["GRANT UNMASK TO reader"]).await;
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["warnings.target_hiding_unknown"]);
    run_all(&two, &FILTER).await;
    request.replace_rows = true;
    request.target = target(two.clone());
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["warnings.target_row_policy"]);
    assert!(outcome.unapproved());
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_hidden_rows_and_values_are_noticed() {
    on_new_databases(MSSQL, "sight", sql_server_hides).await;
}

fn as_user(profile: &ConnectionProfile, name: &str) -> ConnectionProfile {
    let mut profile = profile.clone();
    profile.startup_sql = Some(format!("EXECUTE AS USER = '{name}'"));
    profile
}

/// A login without rights on an alias type is not shown the type. The column
/// is in the copy all the same, with its mask.
async fn sql_server_hides_types(source: ConnectionProfile, [to, _]: [ConnectionProfile; 2]) {
    run_all(
        &source,
        &[
            "CREATE TYPE PhoneNumber FROM varchar(20)",
            "CREATE TABLE people (id int PRIMARY KEY, name nvarchar(20), phone PhoneNumber NULL, mobile PhoneNumber NULL)",
            "INSERT INTO people VALUES (1, 'Ada', '+41 00 111', '+41 00 222')",
            "CREATE USER reader WITHOUT LOGIN",
            "ALTER ROLE db_datareader ADD MEMBER reader",
        ],
    )
    .await;
    let reader = as_user(&source, "reader");
    let mut db = Session::open(&reader).await.expect("reader");
    let listed = "SELECT name FROM sys.types WHERE name = 'PhoneNumber'";
    assert!(texts(&mut db, listed).await.is_empty(), "the type is shown");
    drop(db);

    let mut plan = reviewed(&reader).await;
    let columns = &mut plan.tables.get_mut("dbo.people").expect("people").columns;
    for name in ["phone", "mobile"] {
        assert!(columns.contains_key(name), "{name} is not in the plan");
    }
    let phone = columns.remove("phone").expect("phone");
    let mut request = request_of(reader, plan.clone(), &to);
    says(
        &run(&request).await.expect_err("nobody decided on it"),
        "problems.unplanned_column",
        &["phone"],
    );
    let columns = &mut plan.tables.get_mut("dbo.people").expect("people").columns;
    columns.insert("phone".into(), phone);
    columns.insert("mobile".into(), ColumnRule::new(MaskKind::Null));
    request.plan = plan;
    let outcome = run(&request).await.expect("copy");
    assert_eq!(outcome.rows, 1);
    let mut copy = Session::open(&to).await.expect("copy");
    let kept = "SELECT CONCAT(phone, '|', COALESCE(mobile, 'none')) FROM people";
    assert_eq!(texts(&mut copy, kept).await, ["+41 00 111|none"]);
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_columns_of_a_hidden_type_are_copied() {
    on_new_databases(MSSQL, "types", sql_server_hides_types).await;
}

/// A table with two rows in the source, and two users who may only read it.
async fn people_and_readers(source: &ConnectionProfile, targets: &[ConnectionProfile]) {
    for profile in targets.iter().chain([source]) {
        run_all(
            profile,
            &["CREATE TABLE people (id int PRIMARY KEY, tenant int)"],
        )
        .await;
        for name in ["reader", "second"] {
            run_all(
                profile,
                &[
                    &format!("CREATE USER {name} WITHOUT LOGIN"),
                    &format!("ALTER ROLE db_datareader ADD MEMBER {name}"),
                ],
            )
            .await;
        }
    }
    run_all(source, &["INSERT INTO people VALUES (1, 1), (2, 2)"]).await;
}

/// What one login may leave out of a copy is not agreed to for another.
async fn sql_server_logins(source: ConnectionProfile, [to, _]: [ConnectionProfile; 2]) {
    const POLICY: [&str; 3] = [
        "CREATE SCHEMA sec",
        "CREATE FUNCTION sec.seen(@tenant int) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE @tenant = 1 OR USER_NAME() = 'dbo'",
        "CREATE SECURITY POLICY sec.own ADD FILTER PREDICATE sec.seen(tenant) ON dbo.people",
    ];
    people_and_readers(&source, std::slice::from_ref(&to)).await;
    run_all(&source, &POLICY).await;
    run_all(&source, &["GRANT VIEW DEFINITION TO reader"]).await;

    let mut request = request_of(source.clone(), reviewed(&source).await, &to);
    request.create_structure = false;
    request.replace_rows = true;
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["problems.row_policy"]);
    request.plan.accepted = outcome.acceptable;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean() && outcome.rows == 2, "{outcome:?}");
    request.source = as_user(&source, "reader");
    let outcome = run(&request).await.expect("copy");
    assert_eq!(outcome.rows, 1);
    assert_eq!(keys(&outcome.points), ["problems.row_policy"]);
    assert!(outcome.unapproved());
    for point in &outcome.acceptable {
        assert!(!point.plan_text().contains("reader"), "{point:?}");
    }

    // The policy itself is denied, below the right to the whole database.
    request.plan.accepted.clear();
    run_all(&source, &["DENY VIEW DEFINITION ON SCHEMA::sec TO second"]).await;
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["problems.row_policy"]);
    run_all(&source, &["DENY VIEW DEFINITION ON SCHEMA::sec TO reader"]).await;
    let outcome = run(&request).await.expect("copy");
    assert_eq!(outcome.rows, 1);
    assert_eq!(keys(&outcome.points), ["problems.hiding_unknown"]);
    request.plan.accepted = outcome.acceptable;
    assert!(run(&request).await.expect("copy").is_clean());
    request.source = as_user(&source, "second");
    let outcome = run(&request).await.expect("copy");
    assert_eq!(keys(&outcome.points), ["problems.hiding_unknown"]);
}

/// Rows of a table outside the plan, which nobody but dbo sees, are not deleted
/// along with the rows they refer to.
async fn sql_server_children(source: ConnectionProfile, two: ConnectionProfile, as_dbo: bool) {
    people_and_readers(&source, std::slice::from_ref(&two)).await;
    run_all(
        &two,
        &[
            "ALTER ROLE db_datawriter ADD MEMBER reader",
            "GRANT ALTER ON SCHEMA::dbo TO reader",
            "INSERT INTO people VALUES (1, 1), (2, 2), (3, 3)",
            "CREATE TABLE extra (id int PRIMARY KEY, parent int REFERENCES people ON DELETE CASCADE)",
            "INSERT INTO extra VALUES (1, 3)",
            "CREATE SCHEMA sec",
            "CREATE FUNCTION sec.seen(@id int) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE USER_NAME() = 'dbo'",
            "CREATE SECURITY POLICY sec.own ADD FILTER PREDICATE sec.seen(id) ON dbo.extra",
        ],
    )
    .await;
    let reader = as_user(&two, "reader");
    assert_eq!(count(&reader, "extra").await, 0);
    let mut request = request_of(source.clone(), reviewed(&source).await, &two);
    request.create_structure = false;
    request.replace_rows = true;
    let (key, name) = if as_dbo {
        ("errors.target_policy_referenced", "dbo.extra")
    } else {
        request.target = CopyTarget::Database {
            profile: Box::new(reader.clone()),
            production: false,
        };
        ("errors.target_references_unseen", "dbo.people")
    };
    let error = run(&request).await.expect_err("hidden rows would go");
    says(&error, key, &[name]);
    assert_eq!(count(&two, "extra").await, 1);
    assert_eq!(count(&two, "people").await, 3);
    if as_dbo {
        // Switching the policy off helps, as the message says: the row shows.
        run_all(&two, &["ALTER SECURITY POLICY sec.own WITH (STATE = OFF)"]).await;
        let error = run(&request).await.expect_err("a row refers to them");
        says(&error, "errors.target_referenced", &["dbo.extra"]);
        // With nothing to delete, neither the policy nor the row matters.
        run_all(
            &two,
            &[
                "DELETE FROM people",
                "INSERT INTO extra VALUES (2, NULL)",
                "ALTER SECURITY POLICY sec.own WITH (STATE = ON)",
            ],
        )
        .await;
        assert_eq!(run(&request).await.expect("copy").rows, 2);
        return;
    }
    // What would have happened: a delete takes the rows it does not see.
    run_all(&reader, &["DELETE FROM people"]).await;
    assert_eq!(count(&two, "extra").await, 0);
    // With nothing to delete there is nothing to stop.
    let outcome = run(&request).await.expect("copy");
    assert_eq!(outcome.rows, 2);
    assert!(keys(&outcome.points).contains(&"warnings.target_hiding_unknown"));
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_hidden_rows_are_accepted_per_login() {
    on_new_databases(MSSQL, "logins", sql_server_logins).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_rows_behind_a_policy_are_not_deleted_along() {
    on_new_databases(MSSQL, "children", |source, [to, _]| {
        sql_server_children(source, to, true)
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_rows_that_may_be_hidden_are_not_deleted_along() {
    on_new_databases(MSSQL, "unsure", |source, [to, _]| {
        sql_server_children(source, to, false)
    })
    .await;
}

const ACTIONS: [&str; 3] = ["CASCADE", "SET NULL", "SET DEFAULT"];

/// The rows of a table that refers to `people`, as `id:parent`.
async fn kids(profile: &ConnectionProfile, table: &str) -> Vec<String> {
    let mut db = Session::open(profile).await.expect("open");
    let sql = format!("SELECT CONCAT(id, ':', COALESCE(parent, 0)) FROM {table} ORDER BY id");
    texts(&mut db, &sql).await
}

/// A copy from `source` that replaces rows, as another login of the target.
fn as_login(request: &CopyRequest, profile: &ConnectionProfile) -> CopyRequest {
    let mut other = request_of(request.source.clone(), request.plan.clone(), profile);
    other.create_structure = false;
    other.replace_rows = true;
    other
}

/// A table that the login does not see at all refers to the rows being
/// replaced: one user has no right to it, for another its definition is denied.
async fn sql_server_unseen(source: ConnectionProfile, [two, _]: [ConnectionProfile; 2]) {
    const HELD: &str = "errors.target_references_unseen";
    people_and_readers(&source, &[]).await;
    run_all(
        &two,
        &[
            "CREATE TABLE people (id int PRIMARY KEY, tenant int)",
            "CREATE SCHEMA audit",
            "CREATE USER plain WITHOUT LOGIN",
            "CREATE USER denied WITHOUT LOGIN",
            "CREATE USER whole WITHOUT LOGIN",
            "GRANT SELECT, INSERT, DELETE, ALTER ON dbo.people TO plain, denied, whole",
            "GRANT VIEW DEFINITION TO denied, whole",
            "GRANT SELECT TO whole",
        ],
    )
    .await;
    let mut request = request_of(source.clone(), reviewed(&source).await, &two);
    request.create_structure = false;
    request.replace_rows = true;
    let [plain, denied, whole] =
        ["plain", "denied", "whole"].map(|name| as_login(&request, &as_user(&two, name)));
    for action in ACTIONS {
        for (who, login) in [("plain", &plain), ("denied", &denied)] {
            run_all(
                &two,
                &[
                    "DROP TABLE IF EXISTS audit.extra",
                    "DELETE FROM people",
                    "INSERT INTO people VALUES (1, 1), (2, 2), (3, 3)",
                    &format!("CREATE TABLE audit.extra (id int PRIMARY KEY, parent int DEFAULT NULL REFERENCES people ON DELETE {action})"),
                    "INSERT INTO audit.extra VALUES (1, 3)",
                    "DENY VIEW DEFINITION ON audit.extra TO denied",
                ],
            )
            .await;
            let mut db = Session::open(&as_user(&two, who)).await.expect("open");
            assert_eq!(
                db.count("SELECT COUNT(*) FROM sys.foreign_keys").await.ok(),
                Some(0),
                "{who} sees the foreign key"
            );
            drop(db);
            let found = run(login).await;
            assert_eq!(kids(&two, "audit.extra").await, ["1:3"], "{who} {action}");
            says(&found.expect_err("unseen rows"), HELD, &["dbo.people"]);
            assert_eq!(count(&two, "people").await, 3);
        }
    }
    let error = run(&whole).await.expect_err("a row refers to them");
    says(&error, "errors.target_referenced", &["audit.extra"]);

    // Emptying the table yourself always works, whatever refers to it.
    run_all(&two, &["DELETE FROM people"]).await;
    assert_eq!(run(&plain).await.expect("copy").rows, 2);
    says(
        &run(&plain).await.expect_err("filled again"),
        HELD,
        &["dbo.people"],
    );
    // So does a table that nothing refers to.
    run_all(&two, &["DROP TABLE audit.extra"]).await;
    for login in [&plain, &denied, &whole] {
        assert_eq!(run(login).await.expect("copy").rows, 2);
    }
}

async fn count(profile: &ConnectionProfile, table: &str) -> u64 {
    let mut db = Session::open(profile).await.expect("open");
    db.count(&format!("SELECT COUNT(*) FROM {table}"))
        .await
        .expect("count")
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_tables_nobody_shows_are_not_touched() {
    on_new_databases(MSSQL, "unseen", sql_server_unseen).await;
}

/// The same on MySQL and MariaDB, where a login sees only the tables it has a
/// right to, and foreign keys reach into other databases.
async fn mysql_unseen(source: ConnectionProfile, [two, other]: [ConnectionProfile; 2]) {
    const HELD: &str = "errors.target_references_unseen";
    const LOW: &str = "'masked_copies_low'@'%'";
    const TABLE: &str = "CREATE TABLE people (id int PRIMARY KEY, tenant int)";
    const FILL: &str = "REPLACE INTO people VALUES (1, 1), (2, 2), (3, 3)";
    let [here, there] = [&two, &other].map(|profile| profile.database.clone().expect("a name"));
    let password = format!("Mc1!{}", uuid::Uuid::new_v4().simple());
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: password.clone(),
    };
    let mut low = two.clone();
    low.authentication =
        ConnectionProfile::sql_login("low", &two.server, "masked_copies_low", secret)
            .authentication;
    run_all(
        &source,
        &[TABLE, "INSERT INTO people VALUES (1, 1), (2, 2)"],
    )
    .await;
    run_all(
        &two,
        &[
            TABLE,
            FILL,
            &format!("DROP USER IF EXISTS {LOW}"),
            &format!("CREATE USER {LOW} IDENTIFIED BY '{password}'"),
            &format!("GRANT SELECT, INSERT, DELETE ON {here}.people TO {LOW}"),
            &format!("GRANT TRIGGER ON {here}.* TO {LOW}"),
        ],
    )
    .await;
    let mut admin = request_of(source.clone(), reviewed(&source).await, &two);
    admin.create_structure = false;
    admin.replace_rows = true;
    let low = as_login(&admin, &low);

    for action in ["CASCADE", "SET NULL"] {
        run_all(
            &two,
            &[
                "DROP TABLE IF EXISTS extra",
                FILL,
                &format!("CREATE TABLE extra (id int PRIMARY KEY, parent int, FOREIGN KEY (parent) REFERENCES people (id) ON DELETE {action})"),
                "INSERT INTO extra VALUES (1, 3)",
            ],
        )
        .await;
        let found = run(&low).await;
        assert_eq!(kids(&two, "extra").await, ["1:3"], "{action}");
        assert_eq!(
            count(&two, "people").await,
            3,
            "{action}: row 3 is referred to"
        );
        says(&found.expect_err("unseen rows"), HELD, &["people"]);
    }
    // Emptying the table yourself always works.
    run_all(&two, &["DELETE FROM people"]).await;
    assert_eq!(run(&low).await.expect("copy").rows, 2);
    // With a right to the whole database the table shows.
    run_all(
        &two,
        &[
            "INSERT INTO extra VALUES (2, 2)",
            &format!("GRANT SELECT ON {here}.* TO {LOW}"),
        ],
    )
    .await;
    let error = run(&low).await.expect_err("a row refers to them");
    says(&error, "errors.target_referenced", &["extra"]);
    run_all(&two, &["DROP TABLE extra"]).await;
    assert_eq!(run(&low).await.expect("copy").rows, 2);

    // From another database, under a name that files spell differently.
    let far = format!("{there}.`Kid #ä@0023`");
    run_all(
        &other,
        &[
            &format!("CREATE TABLE {far} (id int PRIMARY KEY, parent int, FOREIGN KEY (parent) REFERENCES {here}.people (id) ON DELETE CASCADE)"),
            &format!("INSERT INTO {far} VALUES (1, 2)"),
        ],
    )
    .await;
    let error = run(&admin).await.expect_err("a row refers to them");
    says(&error, "errors.target_referenced", &[&there, "Kid #ä@0023"]);
    // This login has no right to the other database. Only InnoDB's own list
    // tells about it, which takes the right PROCESS.
    let found = run(&low).await;
    assert_eq!(found.expect("nothing tells").rows, 2);
    run_all(&two, &[&format!("GRANT PROCESS ON *.* TO {LOW}")]).await;
    let error = run(&low).await.expect_err("unseen rows");
    says(&error, HELD, &["people"]);
    run_all(&other, &[&format!("DELETE FROM {far}")]).await;
    assert_eq!(run(&admin).await.expect("copy").rows, 2);
    if two.database_type == DatabaseType::MySql {
        // A right to everything, less one database: only the target counts.
        let was = count(&two, "DUAL WHERE @@global.partial_revokes = 1").await;
        run_all(
            &two,
            &[
                "SET GLOBAL partial_revokes = 1",
                &format!("REVOKE ALL PRIVILEGES, GRANT OPTION FROM {LOW}"),
                &format!("GRANT SELECT, INSERT, DELETE ON {here}.people TO {LOW}"),
                &format!("GRANT SELECT, TRIGGER ON *.* TO {LOW}"),
                &format!("REVOKE SELECT ON mysql.* FROM {LOW}"),
            ],
        )
        .await;
        let elsewhere = run(&low).await;
        run_all(&two, &[&format!("REVOKE SELECT ON {here}.* FROM {LOW}")]).await;
        let here_too = run(&low).await;
        run_all(
            &two,
            &[
                &format!("REVOKE ALL PRIVILEGES, GRANT OPTION FROM {LOW}"),
                &format!("SET GLOBAL partial_revokes = {was}"),
            ],
        )
        .await;
        assert_eq!(elsewhere.expect("nothing taken back here").rows, 2);
        says(
            &here_too.expect_err("tables may be hidden"),
            HELD,
            &["people"],
        );
    }
    run_all(
        &other,
        &[&format!("DROP TABLE {far}"), &format!("DROP USER {LOW}")],
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_tables_nobody_shows_are_not_touched() {
    on_new_databases(MYSQL, "unseen", mysql_unseen).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn mariadb_tables_nobody_shows_are_not_touched() {
    on_new_databases(MARIADB, "unseen", mysql_unseen).await;
}

/// The same database for a login of this name.
fn logged_in(profile: &ConnectionProfile, user: &str, password: &str) -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: password.to_string(),
    };
    let mut low = profile.clone();
    low.authentication =
        ConnectionProfile::sql_login("low", &profile.server, user, secret).authentication;
    low
}

/// MySQL and MariaDB leave out triggers and routines this login has no right to,
/// and say nothing. The copy lacks them, or they change what is copied.
async fn mysql_unseen_code(source: ConnectionProfile, [to, _]: [ConnectionProfile; 2]) {
    const LOW: &str = "'masked_copies_o''code'@'%'";
    const POINT: &str = "warnings.code_unseen";
    let from = source.database.clone().expect("a name");
    let password = format!("Mc1!{}", uuid::Uuid::new_v4().simple());
    let login = |profile: &ConnectionProfile| logged_in(profile, "masked_copies_o'code", &password);
    let maria = source.database_type == DatabaseType::MariaDb;
    let routines = if maria {
        "SELECT ON mysql.proc"
    } else {
        "SHOW_ROUTINE ON *.*"
    };
    run_all(
        &source,
        &[
            "CREATE TABLE people (id int PRIMARY KEY, tenant int)",
            "INSERT INTO people VALUES (1, 1), (2, 2)",
            "CREATE TRIGGER marks BEFORE INSERT ON people FOR EACH ROW SET NEW.tenant = 99",
            "CREATE PROCEDURE note() SELECT 1",
            &format!("DROP USER IF EXISTS {LOW}"),
            &format!("CREATE USER {LOW} IDENTIFIED BY '{password}'"),
            // The login for reading that most people would make.
            &format!("GRANT SELECT, SHOW VIEW ON {from}.* TO {LOW}"),
        ],
    )
    .await;
    let code = async |profile: &ConnectionProfile| {
        let mut db = Session::open(profile).await.expect("open");
        let sql = "SELECT CONCAT((SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()), ' ', (SELECT COUNT(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE()))";
        texts(&mut db, sql).await.remove(0)
    };
    println!(
        "{:?}: a login with SELECT sees {} of {}",
        source.database_type,
        code(&login(&source)).await,
        code(&source).await
    );
    let emptied = async || {
        rebuild(
            if maria { &MARIADB } else { &MYSQL },
            &[to.database.as_deref().expect("a name")],
            true,
        )
        .await
    };
    let mut request = request_of(login(&source), reviewed(&login(&source)).await, &to);
    let outcome = run(&request).await.expect("copy");
    println!(
        "copied {}, points {:?}",
        code(&to).await,
        keys(&outcome.points)
    );
    assert!(keys(&outcome.points).contains(&POINT), "{outcome:?}");
    assert!(outcome.unapproved());
    // A script for tables that are there says so for their triggers.
    let folder = tempfile::tempdir().expect("folder");
    let mut script = request_of(login(&source), request.plan.clone(), &to);
    script.create_structure = false;
    script.target = CopyTarget::Script {
        path: folder.path().join("copy.sql"),
        overwrite: false,
    };
    let written = run(&script).await.expect("script");
    let said = keys(&written.warnings);
    assert!(
        said.contains(&"warnings.script_triggers_unseen"),
        "{said:?}"
    );
    // Accepted, until the login has other rights.
    request.plan.accepted = outcome.acceptable;
    emptied().await;
    let outcome = run(&request).await.expect("copy");
    assert!(!keys(&outcome.points).contains(&POINT), "{outcome:?}");
    assert!(keys(&outcome.accepted).contains(&POINT), "{outcome:?}");
    run_all(&source, &[&format!("GRANT TRIGGER ON {from}.* TO {LOW}")]).await;
    emptied().await;
    let outcome = run(&request).await.expect("copy");
    assert!(keys(&outcome.points).contains(&POINT), "{outcome:?}");
    // With the rights the message names, the copy is whole and nothing is said.
    run_all(&source, &[&format!("GRANT {routines} TO {LOW}")]).await;
    request.plan.accepted.clear();
    emptied().await;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);
    assert_eq!(code(&to).await, "1 1");

    run_all(&source, &[&format!("DROP USER {LOW}")]).await;
}

/// A trigger this login does not see would write into every row it copies.
async fn mysql_unseen_triggers(source: ConnectionProfile, [two, _]: [ConnectionProfile; 2]) {
    const LOW: &str = "'masked_copies_trig@corp.com'@'%'";
    let there = two.database.clone().expect("a name");
    let password = format!("Mc1!{}", uuid::Uuid::new_v4().simple());
    run_all(
        &source,
        &[
            "CREATE TABLE people (id int PRIMARY KEY, tenant int)",
            "INSERT INTO people VALUES (1, 1), (2, 2)",
        ],
    )
    .await;
    run_all(
        &two,
        &[
            &format!("DROP USER IF EXISTS {LOW}"),
            &format!("CREATE USER {LOW} IDENTIFIED BY '{password}'"),
            "CREATE TABLE people (id int PRIMARY KEY, tenant int)",
            "CREATE TRIGGER marks BEFORE INSERT ON people FOR EACH ROW SET NEW.tenant = 99",
            &format!("GRANT SELECT, INSERT, DELETE ON {there}.* TO {LOW}"),
        ],
    )
    .await;
    let mut request = request_of(
        source.clone(),
        reviewed(&source).await,
        &logged_in(&two, "masked_copies_trig@corp.com", &password),
    );
    request.create_structure = false;
    let found = run(&request).await;
    let mut db = Session::open(&two).await.expect("open");
    let rows = db.count("SELECT COUNT(*) FROM people WHERE tenant = 99");
    assert_eq!(
        rows.await.ok(),
        Some(0),
        "rows a hidden trigger has changed"
    );
    let error = found.expect_err("a trigger may be there");
    // Newer MariaDB versions show the trigger to a login that may write.
    let shown = two.database_type == DatabaseType::MariaDb
        && error.to_string().contains("cannot pause them");
    let (key, name) = if shown {
        ("errors.target_triggers", "people")
    } else {
        ("errors.target_triggers_unseen", "TRIGGER")
    };
    says(&error, key, &[name]);
    run_all(&two, &[&format!("GRANT TRIGGER ON {there}.* TO {LOW}")]).await;
    let error = run(&request).await.expect_err("a trigger");
    says(&error, "errors.target_triggers", &["people"]);
    run_all(&two, &["DROP TRIGGER marks"]).await;
    let outcome = run(&request).await.expect("copy");
    assert!(outcome.is_clean(), "{:?}", outcome.points);
    // Without the right it cannot tell, whether or not there is one.
    let revoke = format!("REVOKE TRIGGER ON {there}.* FROM {LOW}");
    run_all(&two, &[&revoke]).await;
    let error = run(&request).await.expect_err("a trigger may be there");
    says(&error, "errors.target_triggers_unseen", &["TRIGGER"]);
    run_all(&two, &[&format!("DROP USER {LOW}")]).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_triggers_and_routines_nobody_shows_are_mentioned() {
    on_new_databases(MYSQL, "code_unseen", mysql_unseen_code).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn mariadb_triggers_and_routines_nobody_shows_are_mentioned() {
    on_new_databases(MARIADB, "code_unseen", mysql_unseen_code).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MYSQL"]
async fn mysql_triggers_nobody_shows_do_not_fire() {
    on_new_databases(MYSQL, "trigger_unseen", mysql_unseen_triggers).await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn mariadb_triggers_nobody_shows_do_not_fire() {
    on_new_databases(MARIADB, "trigger_unseen", mysql_unseen_triggers).await;
}

/// PostgreSQL shows every foreign key: one in a schema this role may not use,
/// one of a single partition, and one to a partition.
async fn postgres_unseen(source: ConnectionProfile, [two, _]: [ConnectionProfile; 2]) {
    const TABLE: &str =
        "CREATE TABLE people (id int PRIMARY KEY, tenant int) PARTITION BY RANGE (id)";
    const PART: &str = "CREATE TABLE people_all PARTITION OF people FOR VALUES FROM (0) TO (100)";
    const FILL: &str = "INSERT INTO people VALUES (1, 1), (2, 2), (3, 3)";
    run_all(
        &source,
        &[TABLE, PART, "INSERT INTO people VALUES (1, 1), (2, 2)"],
    )
    .await;
    run_all(
        &two,
        &[
            "DO $$ BEGIN CREATE ROLE masked_copies_low; EXCEPTION WHEN duplicate_object THEN NULL; END $$",
            TABLE,
            PART,
            "CREATE SCHEMA audit",
            "GRANT SELECT, INSERT, DELETE ON people TO masked_copies_low",
        ],
    )
    .await;
    let mut admin = request_of(source.clone(), reviewed(&source).await, &two);
    admin.create_structure = false;
    admin.replace_rows = true;
    let mut role = two.clone();
    role.startup_sql = Some("SET ROLE masked_copies_low".into());
    let low = as_login(&admin, &role);
    for (what, made, parent) in [
        ("whole", "audit.extra", "people"),
        ("a partition refers", "audit.extra_1", "people"),
        ("to a partition", "audit.extra", "people_all"),
    ] {
        run_all(
            &two,
            &[
                "DROP TABLE IF EXISTS audit.extra",
                "DELETE FROM people",
                FILL,
                "CREATE TABLE audit.extra (id int, parent int) PARTITION BY RANGE (id)",
                "CREATE TABLE audit.extra_1 PARTITION OF audit.extra FOR VALUES FROM (0) TO (100)",
                &format!("ALTER TABLE {made} ADD FOREIGN KEY (parent) REFERENCES {parent} (id) ON DELETE CASCADE"),
                "INSERT INTO audit.extra VALUES (1, 3)",
            ],
        )
        .await;
        for (login, key, name) in [
            (&admin, "errors.target_referenced", "audit.extra"),
            (&low, "errors.target_references_unseen", "people"),
        ] {
            let found = run(login).await;
            assert_eq!(kids(&two, "audit.extra").await, ["1:3"], "{what}");
            says(&found.expect_err(what), key, &[name]);
        }
    }
    run_all(&two, &["DELETE FROM people"]).await;
    assert_eq!(run(&low).await.expect("copy").rows, 2);
    run_all(&two, &["DROP TABLE audit.extra"]).await;
    assert_eq!(run(&low).await.expect("copy").rows, 2);
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_PG"]
async fn postgres_tables_out_of_reach_are_not_touched() {
    on_new_databases(PG, "unseen", postgres_unseen).await;
}

/// Without a snapshot a row can go between choosing it and reading it.
#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_rows_that_vanish_are_a_point() {
    on_new_databases(MSSQL, "vanish", |source, [to, _]| async move {
        run_all(
            &source,
            &[
                "CREATE TABLE a (id int PRIMARY KEY)",
                "INSERT INTO a VALUES (1), (2), (3)",
            ],
        )
        .await;
        let request = request_of(source.clone(), reviewed(&source).await, &to);
        let (events, mut seen) = unbounded_channel();
        let services = Services::new();
        let cancel = CopyCancel::default();
        let delete = async {
            while let Some(event) = seen.recv().await {
                // The rows are chosen by now, and none is read yet.
                if matches!(event, CopyEvent::CreatingStructure) {
                    run_all(&source, &["DELETE FROM a WHERE id = 2"]).await;
                    break;
                }
            }
        };
        let (outcome, ()) = tokio::join!(run_copy(&services, &request, &cancel, &events), delete);
        let outcome = outcome.expect("copy");
        assert_eq!(outcome.rows, 2);
        assert_eq!(keys(&outcome.points), ["warnings.rows_gone"]);
        assert!(outcome.unapproved() && !outcome.is_clean());
        assert!(outcome.acceptable.is_empty());
    })
    .await;
}

/// The copy has the current rows, and the result says that it lacks the rest.
async fn row_history(source: ConnectionProfile, to: ConnectionProfile, table: &str) {
    let plan = reviewed(&source).await;
    let outcome = run(&request_of(source.clone(), plan, &to))
        .await
        .expect("copy");
    let told: Vec<&str> = outcome
        .warnings
        .iter()
        .filter(|w| w.key() == Some("services.masked_copy.problems.row_history"))
        .map(|w| w.fallback())
        .collect();
    assert_eq!(told.len(), 1, "{:?}", outcome.warnings);
    assert!(told[0].starts_with(&format!("{table}: ")), "{}", told[0]);
    assert!(outcome.points.is_empty(), "{:?}", outcome.points);
    let mut copy = Session::open(&to).await.expect("copy");
    let sql = "SELECT COUNT(*) FROM prices WHERE amount = 2";
    assert_eq!(copy.count(sql).await.expect("count"), 1);
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MARIADB"]
async fn mariadb_row_history_is_mentioned() {
    on_new_databases(MARIADB, "history", |source, [to, _]| async move {
        run_all(
            &source,
            &[
                "CREATE TABLE prices (id int PRIMARY KEY, amount int) WITH SYSTEM VERSIONING",
                "CREATE TABLE plain (id int PRIMARY KEY)",
                "INSERT INTO prices VALUES (1, 1)",
                "UPDATE prices SET amount = 2",
            ],
        )
        .await;
        row_history(source, to, "prices").await;
    })
    .await;
}

#[tokio::test]
#[ignore = "needs SQLLY_MASKED_COPY_MSSQL"]
async fn sql_server_row_history_is_mentioned() {
    on_new_databases(MSSQL, "history", |source, [to, _]| async move {
        const TABLE: &str = "CREATE TABLE prices (id int PRIMARY KEY, amount int, a datetime2 GENERATED ALWAYS AS ROW START NOT NULL, b datetime2 GENERATED ALWAYS AS ROW END NOT NULL, PERIOD FOR SYSTEM_TIME (a, b)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.old_prices))";
        run_all(
            &source,
            &[
                TABLE,
                "INSERT INTO prices (id, amount) VALUES (1, 1)",
                "UPDATE prices SET amount = 2",
            ],
        )
        .await;
        run_all(&to, &[TABLE]).await;
        let mut request = request_of(source.clone(), reviewed(&source).await, &to);
        request.create_structure = false;
        let outcome = run(&request).await.expect("copy");
        assert_eq!(
            keys(&outcome.warnings)
                .iter()
                .filter(|key| **key == "problems.row_history")
                .count(),
            1,
            "{:?}",
            outcome.warnings
        );
    })
    .await;
}
