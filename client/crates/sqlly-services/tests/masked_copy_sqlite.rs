//! Masked Copy end to end on SQLite files: nothing here needs a server.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef, StudioResult};
use sqlly_services::Services;
use sqlly_services::masked_copy::{
    ColumnRule, CopyCancel, CopyEvent, CopyOutcome, CopyPlan, CopyRequest, CopyTarget, MaskKey,
    MaskKind, RowMode, Severity, count_rows, inspect, preview, run_copy,
};
use tokio::sync::mpsc::unbounded_channel;

const SCHEMA: &str = "
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    full_name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    phone TEXT,
    referred_by INTEGER REFERENCES customers(id),
    favourite_order INTEGER REFERENCES orders(id)
);
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    customer_id INTEGER NOT NULL REFERENCES customers(id),
    total NUMERIC NOT NULL
);
CREATE TABLE products (tenant INTEGER, sku TEXT, title TEXT, PRIMARY KEY (tenant, sku));
CREATE TABLE order_lines (
    order_id INTEGER NOT NULL REFERENCES orders(id),
    tenant INTEGER NOT NULL,
    sku TEXT NOT NULL,
    quantity INTEGER NOT NULL,
    PRIMARY KEY (order_id, tenant, sku),
    FOREIGN KEY (tenant, sku) REFERENCES products(tenant, sku)
);
CREATE TABLE events (customer_id INTEGER REFERENCES customers(id), detail TEXT);
CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 100;
";

struct Fixture {
    folder: tempfile::TempDir,
}

fn profile(path: &Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "masked copy test",
        path.to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;
    profile
}

fn key() -> MaskKey {
    MaskKey::new("integration test secret").expect("key")
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            folder: tempfile::tempdir().expect("folder"),
        };
        let source = fixture.open("source.db");
        source.execute_batch(SCHEMA).expect("schema");
        source
            .execute_batch("PRAGMA foreign_keys = OFF; BEGIN;")
            .expect("begin");
        for id in 1..=60i64 {
            source
                .execute(
                    "INSERT INTO customers VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        id,
                        format!("Realname{id} Realfamily{id}"),
                        format!("person{id}@realcompany.test"),
                        format!("+1 (415) 867-{:04}", id),
                        (id > 1).then_some(id / 2),
                        (id * 10),
                    ],
                )
                .expect("customer");
            for n in 0..3i64 {
                let order = id * 10 + n;
                source
                    .execute(
                        "INSERT INTO orders VALUES (?1, ?2, ?3)",
                        rusqlite::params![order, id, 12.5 * n as f64],
                    )
                    .expect("order");
                source
                    .execute(
                        "INSERT INTO order_lines VALUES (?1, 1, ?2, 2)",
                        rusqlite::params![order, format!("SKU-{:03}", order % 40)],
                    )
                    .expect("line");
            }
            // The same row twice: a table without a key has to keep both.
            for _ in 0..2 {
                source
                    .execute(
                        "INSERT INTO events VALUES (?1, ?2)",
                        rusqlite::params![id, "signed in"],
                    )
                    .expect("event");
            }
        }
        for n in 0..40 {
            source
                .execute(
                    "INSERT INTO products VALUES (1, ?1, ?2)",
                    rusqlite::params![format!("SKU-{n:03}"), format!("Product {n}")],
                )
                .expect("product");
        }
        source.execute_batch("COMMIT").expect("commit");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn open(&self, name: &str) -> Connection {
        Connection::open(self.path(name)).expect("open")
    }

    fn request(&self, plan: CopyPlan, target: &str) -> CopyRequest {
        CopyRequest {
            source: profile(&self.path("source.db")),
            plan,
            key: key(),
            target: CopyTarget::Database {
                profile: Box::new(profile(&self.path(target))),
                production: false,
            },
            create_structure: true,
            replace_rows: false,
            undo_on_leak: false,
        }
    }
}

async fn plan(fixture: &Fixture) -> CopyPlan {
    let inspection = inspect(&profile(&fixture.path("source.db")), &CopyCancel::default())
        .await
        .expect("inspect");
    let mut plan = sqlly_services::masked_copy::suggest::new_plan(&inspection.schema);
    inspection.fill(&mut plan);
    let customers = plan.tables.get_mut("customers").expect("customers");
    customers.rows = RowMode::Start;
    customers.condition = Some("id IN (40, 41)".into());
    customers
        .columns
        .insert("id".into(), ColumnRule::new(MaskKind::Format));
    for (table, column) in [
        ("products", "title"),
        ("products", "sku"),
        ("events", "detail"),
    ] {
        plan.tables
            .get_mut(table)
            .expect("table")
            .columns
            .insert(column.into(), ColumnRule::new(MaskKind::Keep));
    }
    plan
}

async fn run(request: &CopyRequest) -> StudioResult<CopyOutcome> {
    let (events, _keep) = unbounded_channel();
    run_copy(&Services::new(), request, &CopyCancel::default(), &events).await
}

fn number(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).expect(sql)
}

fn texts(db: &Connection, sql: &str) -> Vec<String> {
    let mut statement = db.prepare(sql).expect(sql);
    statement
        .query_map([], |row| row.get(0))
        .expect(sql)
        .collect::<Result<_, _>>()
        .expect(sql)
}

#[tokio::test]
async fn a_subset_arrives_whole_and_masked() {
    let fixture = Fixture::new();
    let plan = plan(&fixture).await;
    let outcome = run(&fixture.request(plan, "target.db")).await.expect("run");
    assert!(outcome.kept);
    let target = fixture.open("target.db");
    // 40 and 41 were asked for; 20, 10, 5, 2 and 1 referred them, one after
    // the other, and come without their own orders beyond the favourite.
    assert_eq!(number(&target, "SELECT count(*) FROM customers"), 7);
    assert_eq!(number(&target, "SELECT count(*) FROM orders"), 2 * 3 + 5);
    assert_eq!(number(&target, "SELECT count(*) FROM events"), 4);
    assert_eq!(
        number(&target, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    let counted: HashMap<&str, u64> = outcome
        .tables
        .iter()
        .map(|table| (table.table.as_str(), table.rows))
        .collect();
    assert_eq!(counted["customers"], 7);
    assert_eq!(
        counted["order_lines"] as i64,
        number(&target, "SELECT count(*) FROM order_lines")
    );
    for email in texts(&target, "SELECT email FROM customers") {
        assert!(email.ends_with("@example.com"), "{email}");
    }
    for name in texts(&target, "SELECT full_name FROM customers") {
        assert!(!name.contains("Real"), "{name}");
    }
    assert!(outcome.leaks.originals > 0);
    assert_eq!(outcome.leaks.findings, []);
    // The view came along.
    assert_eq!(number(&target, "SELECT count(*) FROM big_orders"), 0);
}

#[tokio::test]
async fn the_same_secret_gives_the_same_copy() {
    let fixture = Fixture::new();
    let plan = plan(&fixture).await;
    run(&fixture.request(plan.clone(), "one.db"))
        .await
        .expect("one");
    run(&fixture.request(plan.clone(), "two.db"))
        .await
        .expect("two");
    let mut other = fixture.request(plan, "three.db");
    other.key = MaskKey::new("some different secret").expect("key");
    run(&other).await.expect("three");
    let emails = |name: &str| {
        texts(
            &fixture.open(name),
            "SELECT email FROM customers ORDER BY 1",
        )
    };
    assert_eq!(emails("one.db"), emails("two.db"));
    let first: HashSet<String> = emails("one.db").into_iter().collect();
    assert!(
        emails("three.db")
            .iter()
            .all(|email| !first.contains(email))
    );
}

#[tokio::test]
async fn a_value_kept_elsewhere_is_reported_and_can_undo_the_copy() {
    let fixture = Fixture::new();
    fixture
        .open("source.db")
        .execute(
            "UPDATE events SET detail = 'mail from person40@realcompany.test' WHERE customer_id = 41",
            [],
        )
        .expect("update");
    let plan = plan(&fixture).await;
    let mut request = fixture.request(plan, "target.db");
    let outcome = run(&request).await.expect("run");
    let [finding] = outcome.leaks.findings.as_slice() else {
        panic!("{:?}", outcome.leaks);
    };
    assert_eq!(finding.table, "events");
    assert_eq!(finding.column, "detail");
    assert_eq!(finding.origin, "customers.email");
    assert_eq!(finding.cells, 2);

    request.undo_on_leak = true;
    request.target = CopyTarget::Database {
        profile: Box::new(profile(&fixture.path("undone.db"))),
        production: false,
    };
    let outcome = run(&request).await.expect("run");
    assert!(!outcome.kept);
    assert_eq!(
        number(&fixture.open("undone.db"), "SELECT count(*) FROM customers"),
        0
    );
}

#[tokio::test]
async fn a_script_rebuilds_the_same_rows() {
    let fixture = Fixture::new();
    let plan = plan(&fixture).await;
    run(&fixture.request(plan.clone(), "direct.db"))
        .await
        .expect("direct");
    let script = fixture.path("copy.sql");
    let mut request = fixture.request(plan, "unused.db");
    request.target = CopyTarget::Script {
        path: script.clone(),
        overwrite: false,
    };
    let outcome = run(&request).await.expect("script");
    assert_eq!(outcome.script.as_deref(), Some(script.as_path()));
    let replayed = fixture.open("replayed.db");
    replayed
        .execute_batch(&std::fs::read_to_string(&script).expect("script"))
        .expect("replay");
    let direct = fixture.open("direct.db");
    for sql in [
        "SELECT email || '/' || id || '/' || coalesce(referred_by, '') FROM customers ORDER BY 1",
        "SELECT order_id || '/' || sku FROM order_lines ORDER BY 1",
    ] {
        assert_eq!(texts(&replayed, sql), texts(&direct, sql));
    }
    let again = run(&request).await.expect_err("exists");
    assert!(again.to_string().contains("already exists"), "{again}");
}

/// The sqlite3 shell drops a carriage return before a line feed.
#[tokio::test]
async fn line_ends_in_values_survive_the_sqlite3_shell() {
    let fixture = Fixture::new();
    fixture
        .open("source.db")
        .execute_batch(
            "CREATE TABLE lines (id INTEGER PRIMARY KEY, line TEXT);
             INSERT INTO lines VALUES (1, 'it''s' || char(13, 10) || 'b'), (2, 'c' || char(10) || 'd'), (3, 'e' || char(13) || 'f'), (4, 'g' || char(26) || 'h');
             INSERT INTO lines SELECT 5, replace(printf('%.5000c', 'x'), 'x', 'line {CR}' || char(13, 10));",
        )
        .expect("lines");
    fixture
        .open("source.db")
        .execute_batch(
            "CREATE TABLE two (id INTEGER PRIMARY KEY, a TEXT DEFAULT 'p\r\nq' CHECK (a <> 'x\r\ny'));
             INSERT INTO two (id) VALUES (1);",
        )
        .expect("two");
    let mut plan = plan(&fixture).await;
    let lines = plan.tables.get_mut("lines").expect("lines");
    lines.rows = RowMode::All;
    lines
        .columns
        .insert("line".into(), ColumnRule::new(MaskKind::Keep));
    let script = fixture.path("lines.sql");
    let mut request = fixture.request(plan, "unused.db");
    request.target = CopyTarget::Script {
        path: script.clone(),
        overwrite: false,
    };
    if let Some(two) = request.plan.tables.get_mut("two") {
        two.rows = RowMode::All;
        two.columns
            .insert("a".into(), ColumnRule::new(MaskKind::Keep));
    }
    run(&request).await.expect("script");
    if let Ok(keep) = std::env::var("SQLLY_MASKED_COPY_KEEP_SCRIPT") {
        std::fs::copy(&script, Path::new(&keep).join("sqlite-eol.sql")).expect("keep");
        std::fs::copy(
            fixture.path("source.db"),
            Path::new(&keep).join("sqlite-eol.db"),
        )
        .expect("keep");
    }
    let read = std::fs::read_to_string(&script)
        .expect("script")
        .replace("\r\n", "\n");
    let replayed = fixture.open("replayed.db");
    replayed.execute_batch(&read).expect("replay");
    replayed
        .execute("INSERT INTO two (id) VALUES (2)", [])
        .expect("default");
    replayed
        .execute("INSERT INTO two VALUES (3, 'x' || char(13, 10) || 'y')", [])
        .expect_err("the check still knows its text");
    let sql = "SELECT hex(line) FROM lines ORDER BY id";
    assert!(texts(&replayed, sql) == texts(&fixture.open("source.db"), sql));
    assert_eq!(
        texts(&replayed, "SELECT hex(a) FROM two"),
        ["700D0A71", "700D0A71"]
    );
}

#[tokio::test]
async fn unsafe_targets_are_refused_before_anything_is_written() {
    let fixture = Fixture::new();
    let plan = plan(&fixture).await;
    let refused = async |request: &CopyRequest, words: &str| {
        let error = run(request).await.expect_err(words).to_string();
        assert!(error.contains(words), "{error}");
    };
    refused(&fixture.request(plan.clone(), "source.db"), "same database").await;

    let mut production = fixture.request(plan.clone(), "p.db");
    if let CopyTarget::Database { production, .. } = &mut production.target {
        *production = true;
    }
    refused(&production, "production").await;
    assert!(!fixture.path("p.db").exists());

    let mut undecided = plan.clone();
    undecided
        .tables
        .get_mut("customers")
        .expect("customers")
        .columns
        .remove("phone");
    refused(&fixture.request(undecided, "u.db"), "plan can run: 1").await;

    run(&fixture.request(plan.clone(), "t.db"))
        .await
        .expect("first");
    refused(&fixture.request(plan.clone(), "t.db"), "already has tables").await;
    let mut again = fixture.request(plan, "t.db");
    again.create_structure = false;
    refused(&again, "already has rows").await;
    again.replace_rows = true;
    run(&again).await.expect("replaced");
    assert_eq!(
        number(&fixture.open("t.db"), "SELECT count(*) FROM customers"),
        7
    );
}

#[tokio::test]
async fn a_failed_load_leaves_the_target_as_it_was() {
    let fixture = Fixture::new();
    let plan = plan(&fixture).await;
    let target = fixture.open("target.db");
    target
        .execute_batch(&SCHEMA.replace(
            "quantity INTEGER NOT NULL",
            "quantity INTEGER NOT NULL CHECK (quantity < 2)",
        ))
        .expect("schema");
    let mut request = fixture.request(plan, "target.db");
    request.create_structure = false;
    let error = run(&request).await.expect_err("check").to_string();
    assert!(error.contains("rolled back"), "{error}");
    for table in ["customers", "orders", "products", "order_lines", "events"] {
        assert_eq!(
            number(&target, &format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
}

#[tokio::test]
async fn counting_and_previewing_write_nothing() {
    let fixture = Fixture::new();
    let mut plan = plan(&fixture).await;
    let source = profile(&fixture.path("source.db"));
    let (events, _keep) = unbounded_channel();
    let count = count_rows(&source, &plan, &CopyCancel::default(), &events)
        .await
        .expect("count");
    assert_eq!(count.tables.iter().map(|t| t.rows).sum::<u64>(), count.rows);
    let shown = preview(&source, &plan, &key(), "customers", 5)
        .await
        .expect("preview");
    assert_eq!(shown.rows.len(), 2);
    let email = shown
        .columns
        .iter()
        .position(|c| c == "email")
        .expect("email");
    assert!(shown.masked[email]);
    assert_eq!(
        shown.rows[0].before[email].as_deref(),
        Some("person40@realcompany.test")
    );
    assert_ne!(shown.rows[0].before[email], shown.rows[0].after[email]);

    plan.max_rows = 10;
    let error = count_rows(&source, &plan, &CopyCancel::default(), &events)
        .await
        .expect_err("cap");
    assert!(error.to_string().contains("limit of 10 rows"), "{error}");
}

#[tokio::test]
async fn an_optional_relationship_can_be_cut() {
    let fixture = Fixture::new();
    let mut plan = plan(&fixture).await;
    plan.ignore_relationships
        .insert("customers(referred_by) -> customers(id)".into());
    let source = profile(&fixture.path("source.db"));
    let schema = sqlly_services::masked_copy::load_schema(&source)
        .await
        .expect("schema");
    let blocked: Vec<_> = plan
        .check(&schema, None)
        .into_iter()
        .filter(|problem| problem.severity == Severity::Block)
        .collect();
    assert_eq!(blocked, []);
    let outcome = run(&fixture.request(plan, "target.db")).await.expect("run");
    let target = fixture.open("target.db");
    assert_eq!(number(&target, "SELECT count(*) FROM customers"), 2);
    assert_eq!(
        number(&target, "SELECT count(referred_by) FROM customers"),
        0
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.fallback().contains("2 references")),
        "{:?}",
        outcome.warnings
    );
}

#[tokio::test]
async fn triggers_arrive_but_do_not_fire_for_the_copied_rows() {
    let fixture = Fixture::new();
    fixture
        .open("source.db")
        .execute_batch(
            "CREATE TRIGGER on_order AFTER INSERT ON orders BEGIN INSERT INTO events VALUES (NULL, 'fired'); END;",
        )
        .expect("trigger");
    let plan = plan(&fixture).await;
    run(&fixture.request(plan, "target.db")).await.expect("run");
    let target = fixture.open("target.db");
    let fired = "SELECT count(*) FROM events WHERE detail = 'fired'";
    assert_eq!(number(&target, fired), 0);
    target
        .execute(
            "INSERT INTO orders SELECT 9999, min(id), 1 FROM customers",
            [],
        )
        .expect("order");
    assert_eq!(number(&target, fired), 1);
}

fn keys(outcome: &CopyOutcome) -> Vec<&str> {
    outcome
        .warnings
        .iter()
        .chain(&outcome.points)
        .filter_map(|warning| {
            warning
                .key()?
                .strip_prefix("services.masked_copy.warnings.")
        })
        .collect()
}

#[tokio::test]
async fn unmasked_personal_data_never_passes_without_a_word() {
    let fixture = Fixture::new();
    let source = fixture.open("source.db");
    source
        .execute_batch(
            "UPDATE events SET detail = 'call jo.new@elsewhere.test' WHERE customer_id = 41;
             UPDATE customers SET phone = 'ask at the desk' WHERE id = 40;",
        )
        .expect("update");
    let mut plan = plan(&fixture).await;
    plan.tables
        .get_mut("customers")
        .expect("customers")
        .columns
        .insert("phone".into(), ColumnRule::new(MaskKind::Redact));
    let outcome = run(&fixture.request(plan, "target.db")).await.expect("run");
    // Nobody masked this address elsewhere, so the leak check cannot know it.
    assert_eq!(outcome.leaks.findings, []);
    assert!(keys(&outcome).contains(&"looks_personal"), "{outcome:?}");
    assert!(keys(&outcome).contains(&"not_redacted"), "{outcome:?}");
}

#[tokio::test]
async fn a_copy_that_was_undone_says_what_is_left() {
    let fixture = Fixture::new();
    fixture
        .open("source.db")
        .execute(
            "UPDATE events SET detail = 'mail from person40@realcompany.test'",
            [],
        )
        .expect("update");
    let mut request = fixture.request(plan(&fixture).await, "target.db");
    request.undo_on_leak = true;
    let outcome = run(&request).await.expect("run");
    assert!(!outcome.kept);
    assert!(keys(&outcome).contains(&"undone_structure"), "{outcome:?}");
}

#[tokio::test]
async fn with_nothing_masked_the_leak_check_has_compared_nothing() {
    let fixture = Fixture::new();
    let mut plan = plan(&fixture).await;
    for table in plan.tables.values_mut() {
        for rule in table.columns.values_mut() {
            if rule.mask != MaskKind::Follow {
                *rule = ColumnRule::new(MaskKind::Keep);
            }
        }
    }
    let outcome = run(&fixture.request(plan, "target.db")).await.expect("run");
    assert_eq!(outcome.leaks.originals, 0);
    assert!(keys(&outcome).contains(&"looks_personal"), "{outcome:?}");
}

/// An unfinished script can hold rows the leak check has not looked at.
#[tokio::test]
async fn a_script_that_is_not_finished_leaves_nothing_behind() {
    let fixture = Fixture::new();
    fixture
        .open("source.db")
        .execute(
            "UPDATE events SET detail = 'mail from person40@realcompany.test'",
            [],
        )
        .expect("update");
    let scripts = fixture.path("scripts");
    std::fs::create_dir(&scripts).expect("folder");
    let files = || {
        std::fs::read_dir(&scripts)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into())
            .collect::<Vec<String>>()
    };
    let mut request = fixture.request(plan(&fixture).await, "unused.db");
    request.undo_on_leak = true;
    request.target = CopyTarget::Script {
        path: scripts.join("copy.sql"),
        overwrite: true,
    };

    let outcome = run(&request).await.expect("leak");
    assert!(!outcome.kept && outcome.script.is_none(), "{outcome:?}");
    assert_eq!(files(), [""; 0], "after a leak");

    let (events, mut seen) = unbounded_channel();
    let cancel = CopyCancel::default();
    let services = Services::new();
    let copy = run_copy(&services, &request, &cancel, &events);
    let stop = async {
        while let Some(event) = seen.recv().await {
            if matches!(event, CopyEvent::Writing { .. }) {
                break;
            }
        }
        cancel.cancel();
        files()
    };
    let (stopped, during) = tokio::join!(copy, stop);
    assert!(stopped.is_err());
    assert!(
        matches!(during.as_slice(), [name] if name.starts_with(".sqlly-masked-copy-")),
        "{during:?}"
    );
    assert_eq!(files(), [""; 0], "after Stop");

    // A folder in the way: the error comes when the file is complete.
    request.undo_on_leak = false;
    std::fs::create_dir(scripts.join("copy.sql")).expect("in the way");
    run(&request).await.expect_err("in the way");
    assert_eq!(files(), ["copy.sql"], "after an error");
}

#[tokio::test]
async fn a_script_never_replaces_the_source_file() {
    let fixture = Fixture::new();
    let mut request = fixture.request(plan(&fixture).await, "unused.db");
    let source = fixture.path("source.db");
    let before = std::fs::read(&source).expect("source");
    request.target = CopyTarget::Script {
        path: source.clone(),
        overwrite: true,
    };
    let error = run(&request).await.expect_err("source").to_string();
    assert!(error.contains("source database"), "{error}");
    assert!(std::fs::read(&source).expect("source") == before);
}

#[tokio::test]
async fn photos_and_long_numbers_need_a_decision() {
    let fixture = Fixture::new();
    fixture
        .open("source.db")
        .execute_batch(
            "CREATE TABLE people (id INTEGER PRIMARY KEY, photo BLOB, reach INTEGER, floor INTEGER, assigned TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
             INSERT INTO people SELECT i, x'FFD8', 4158670000 + i, i % 5, CASE i % 3 WHEN 0 THEN 'Anna Miller' WHEN 1 THEN 'Jo O''Neill' ELSE 'Wei Chen' END FROM n;",
        )
        .expect("people");
    let plan = plan(&fixture).await;
    let columns = &plan.tables["people"].columns;
    for column in ["photo", "reach"] {
        assert_eq!(columns[column].mask, MaskKind::Undecided, "{column}");
    }
    assert_ne!(columns["assigned"].mask, MaskKind::Keep);
    assert_eq!(columns["floor"].mask, MaskKind::Keep);
}
