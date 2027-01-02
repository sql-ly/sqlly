use chrono::{Duration, TimeZone, Utc};
use sqlly_lang::sqlmodel::DatabaseType;
use uuid::Uuid;

use super::key::{AgentScope, ColumnRule, hash_secret};
use super::sql_scope::{Catalog, CatalogObject, check, check_change, mentions_hidden};
use super::store::HubStore;
use super::{tools, usage};
use crate::mcp::policy::{ConnectionScope, McpMode, McpPolicy};
use crate::mcp::rate_limit::RateClass;

fn object(schema: &str, name: &str, columns: &[&str]) -> CatalogObject {
    CatalogObject {
        schema: schema.into(),
        name: name.into(),
        is_view: false,
        columns: columns.iter().map(|c| (*c).to_string()).collect(),
        parent: None,
    }
}

fn catalog() -> Catalog {
    Catalog {
        database: "shop".into(),
        objects: vec![
            object("public", "customers", &["id", "name", "ssn"]),
            object("public", "orders", &["id", "customer_id", "total"]),
            object("hr", "salaries", &["id", "amount"]),
            CatalogObject {
                is_view: true,
                ..object("public", "people", &["id", "label"])
            },
            CatalogObject {
                parent: Some(("public".into(), "customers".into())),
                ..object("public", "customers_2027", &["id", "name", "ssn"])
            },
        ],
    }
}

fn scope() -> AgentScope {
    let mut scope = AgentScope::default();
    scope.tables.allow = vec!["public.*".into()];
    scope.columns = vec![ColumnRule {
        table: "public.customers".into(),
        allow: Vec::new(),
        deny: vec!["ssn".into()],
    }];
    scope
}

fn pg(sql: &str) -> Result<String, String> {
    check(DatabaseType::Postgres, sql, &scope(), &catalog(), false).map(|checked| checked.sql)
}

#[test]
fn a_hidden_column_cannot_be_read_in_any_form() {
    for sql in [
        "SELECT ssn FROM customers",
        "SELECT \"ssn\" FROM customers",
        "SELECT c.ssn AS name FROM customers c",
        "SELECT upper(ssn) FROM public.customers",
        "SELECT id FROM customers WHERE ssn LIKE '1%'",
        "SELECT id FROM customers ORDER BY ssn",
        "SELECT c FROM customers c",
        "SELECT to_json(c) FROM customers c",
        "SELECT x.a FROM (SELECT ssn AS a FROM customers) x",
        "WITH x AS (SELECT ssn AS a FROM customers) SELECT a FROM x",
        "SELECT * FROM customers AS c(a, b, d)",
        "SELECT o.id FROM orders o JOIN customers c USING (ssn)",
        "SELECT o.id FROM orders o NATURAL JOIN customers c",
        "SELECT total, (SELECT ssn FROM customers LIMIT 1) FROM orders",
        "SELECT id FROM orders UNION SELECT ssn FROM customers",
        "TABLE customers",
        "SELECT ssn FROM customers_2027",
        "SELECT id /* */ , ssn FROM customers",
    ] {
        let result = pg(sql);
        assert!(
            result
                .as_ref()
                .is_err_and(|why| why.starts_with("refused:")),
            "{sql}: {result:?}"
        );
    }
}

#[test]
fn a_star_becomes_the_columns_the_key_may_see() {
    let sql = pg("SELECT * FROM customers").unwrap();
    assert!(sql.contains("\"id\"") && sql.contains("\"name\""), "{sql}");
    assert!(!sql.contains('*') && !sql.contains("ssn"), "{sql}");
    let sql = pg("SELECT o.*, c.* FROM orders o JOIN customers c ON c.id = o.customer_id").unwrap();
    assert!(sql.contains("o.*") && sql.contains("c.\"name\""), "{sql}");
    assert!(!sql.contains("ssn"), "{sql}");
}

#[test]
fn ordinary_queries_still_run() {
    for sql in [
        "SELECT id, name FROM customers",
        "SELECT count(*) FROM customers",
        "SELECT c.name, sum(o.total) AS spent FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.name ORDER BY spent",
        "WITH x AS (SELECT id FROM orders) SELECT id FROM x",
        "SELECT * FROM orders",
    ] {
        assert!(pg(sql).is_ok(), "{sql}: {:?}", pg(sql));
    }
}

#[test]
fn tables_outside_the_scope_and_unknown_things_are_refused() {
    for sql in [
        "SELECT * FROM hr.salaries",
        "SELECT * FROM salaries",
        "SELECT id FROM orders WHERE id IN (SELECT id FROM hr.salaries)",
        "SELECT * FROM missing",
        "SELECT * FROM other.public.orders",
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT pg_read_file('/etc/passwd') FROM orders",
        "SELECT * FROM dblink('x', 'select 1') AS t(a int)",
        "WITH orders AS (SELECT 1 AS id) SELECT id FROM orders",
        "SELECT 1; SELECT 2",
        "DELETE FROM orders",
        "SELECT id INTO copy FROM orders",
        "",
    ] {
        assert!(pg(sql).is_err(), "{sql}");
    }
}

#[test]
fn comments_are_not_sent() {
    let sql = pg("SELECT id -- all\nFROM orders /* it's */ WHERE id = 1").unwrap();
    assert!(!sql.contains("--") && !sql.contains("/*"), "{sql}");
    assert!(sql.contains("WHERE id = 1"), "{sql}");
}

#[test]
fn a_view_is_handed_back_to_be_followed_unless_trusted() {
    let sql = "SELECT id FROM people";
    let checked = check(DatabaseType::Postgres, sql, &scope(), &catalog(), false).unwrap();
    assert_eq!(
        checked.views,
        [("public".to_string(), "people".to_string())]
    );
    let mut trusting = scope();
    trusting.trusted_views = vec!["public.people".into()];
    let checked = check(DatabaseType::Postgres, sql, &trusting, &catalog(), false).unwrap();
    assert!(checked.views.is_empty());

    let inside = |text: &str| check(DatabaseType::Postgres, text, &scope(), &catalog(), true);
    assert!(inside("SELECT id, ssn AS label FROM customers").is_err());
    assert!(inside("SELECT * FROM customers").is_err());
    assert!(inside("CREATE VIEW people AS SELECT id, name AS label FROM customers").is_ok());
}

#[test]
fn engines_that_cannot_be_followed_are_refused() {
    for engine in [DatabaseType::Redis, DatabaseType::Kusto] {
        assert!(check(engine, "GET a", &scope(), &catalog(), false).is_err());
    }
}

#[test]
fn a_proposed_change_stays_within_the_scope() {
    let change = |sql: &str| check_change(DatabaseType::Postgres, sql, &scope(), &catalog());
    assert!(change("UPDATE orders SET total = 0 WHERE id = 1").is_ok());
    assert!(change("UPDATE hr.salaries SET amount = 0").is_err());
    assert!(change("UPDATE customers SET ssn = NULL").is_err());
    assert!(change("this is not sql").is_err());
}

#[test]
fn a_key_only_narrows_the_policy() {
    let dir = tempfile::tempdir().unwrap();
    let store = HubStore::at(dir.path());
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let scope = AgentScope {
        connections: ConnectionScope::Allow(vec![a, b]),
        max_rows: 1_000_000,
        propose_changes: true,
        ..AgentScope::default()
    };
    let (key, _) = store.create("Codex", scope, None, now).unwrap();
    let base = McpPolicy {
        mode: McpMode::ReadOnly,
        connections: ConnectionScope::Allow(vec![b]),
        max_rows: 10,
        ..McpPolicy::default()
    };
    let narrowed = key.narrow(base);
    assert!(!narrowed.allows_connection(a));
    assert!(narrowed.allows_connection(b));
    assert_eq!(narrowed.max_rows, 10);
    assert!(!narrowed.allows_writes());
}

#[test]
fn only_the_digest_is_stored_and_an_ended_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = HubStore::at(dir.path());
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let end = Some(now + Duration::days(1));
    let (key, secret) = store
        .create("Claude", AgentScope::default(), end, now)
        .unwrap();
    let file = std::fs::read_to_string(dir.path().join("keys.json")).unwrap();
    assert!(!file.contains(&secret));
    assert_eq!(key.hash, hash_secret(&secret));
    assert_eq!(store.authenticate(&secret, now).unwrap().id, key.id);
    assert!(store.authenticate("sqlly_ak_wrong", now).is_err());
    assert!(
        store
            .authenticate(&secret, now + Duration::days(2))
            .is_err()
    );

    let (_, renewed) = store.renew(key.id).unwrap();
    assert!(store.current(key.id, &key.hash, now).is_err());
    assert!(store.authenticate(&renewed, now).is_ok());
    store.revoke(key.id, now).unwrap();
    assert!(store.authenticate(&renewed, now).is_err());
    assert!(store.current(key.id, &hash_secret(&renewed), now).is_err());
}

#[test]
fn a_damaged_key_file_locks_agents_out() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("keys.json"), "{").unwrap();
    let store = HubStore::at(dir.path());
    assert!(store.load().is_err());
    assert!(store.set_require_key(false).is_err());
    let text = std::fs::read_to_string(dir.path().join("keys.json")).unwrap();
    assert_eq!(text, "{");
}

#[test]
fn limits_hold_across_processes_and_days() {
    let dir = tempfile::tempdir().unwrap();
    let (id, now) = (
        Uuid::new_v4(),
        Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap(),
    );
    let scope = AgentScope {
        queries_per_minute: 2,
        rows_per_day: Some(10),
        ..AgentScope::default()
    };
    let take = |at| usage::take(dir.path(), id, &scope, RateClass::Query, 1, at);
    assert!(take(now).is_ok() && take(now).is_ok());
    assert!(take(now).unwrap_err().starts_with("rate_limited:"));
    assert!(take(now + Duration::seconds(61)).is_ok());

    assert!(usage::add_rows(dir.path(), id, &scope, 10, now).is_ok());
    assert!(usage::check_rows(dir.path(), id, &scope, now).is_err());
    assert!(usage::add_rows(dir.path(), id, &scope, 1, now).is_err());
    assert!(usage::check_rows(dir.path(), id, &scope, now + Duration::days(1)).is_ok());
    // A clock that goes back over midnight does not start a new day.
    assert!(usage::check_rows(dir.path(), id, &scope, now - Duration::days(1)).is_err());
}

#[test]
fn a_waiting_change_needs_the_connection_to_stay_in_the_scope() {
    let dir = tempfile::tempdir().unwrap();
    let store = HubStore::at(dir.path());
    let now = Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
    let (kept, removed) = (Uuid::new_v4(), Uuid::new_v4());
    let scope = AgentScope {
        connections: ConnectionScope::Allow(vec![kept]),
        propose_changes: true,
        ..AgentScope::default()
    };
    let (key, _) = store.create("Codex", scope, None, now).unwrap();
    assert!(store.may_still_change(key.id, kept, now).is_ok());
    assert!(store.may_still_change(key.id, removed, now).is_err());
}

fn only_id_and_name() -> AgentScope {
    AgentScope {
        columns: vec![ColumnRule {
            table: "public.customers".into(),
            allow: vec!["id".into(), "name".into()],
            deny: Vec::new(),
        }],
        ..scope()
    }
}

#[test]
fn a_with_query_does_not_hide_the_table_behind_its_name() {
    for sql in [
        "WITH pg_stats AS (SELECT * FROM pg_stats) SELECT * FROM pg_stats",
        "SELECT * FROM pg_shadow WHERE EXISTS (WITH pg_shadow AS (SELECT 1) SELECT 1 FROM pg_shadow)",
        "WITH \"PG_STATS\" AS (SELECT 1 AS a) SELECT * FROM pg_stats",
        "WITH a AS (SELECT * FROM pg_stats), pg_stats AS (SELECT 1 AS b) SELECT * FROM a",
        "WITH RECURSIVE pg_stats AS (SELECT * FROM pg_stats) SELECT * FROM pg_stats",
    ] {
        assert!(pg(sql).is_err(), "{sql}");
    }
    let recursive = "AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM x WHERE n < 5) SELECT n FROM x";
    assert!(pg(&format!("WITH RECURSIVE x {recursive}")).is_ok());
    assert!(pg(&format!("WITH x {recursive}")).is_err());
    let server = format!("WITH x {recursive}");
    assert!(
        check(
            DatabaseType::SqlServer,
            &server,
            &scope(),
            &catalog(),
            false
        )
        .is_ok()
    );
    for sql in [
        "WITH a AS (SELECT id FROM orders), b AS (SELECT id FROM a) SELECT id FROM b",
        "WITH a AS (SELECT id FROM orders) SELECT id FROM orders WHERE id IN (SELECT id FROM a)",
        "WITH a AS (SELECT id, name FROM customers) SELECT a.name FROM a JOIN customers c ON c.id = a.id",
    ] {
        assert!(pg(sql).is_ok(), "{sql}: {:?}", pg(sql));
    }
}

#[test]
fn an_alias_does_not_vouch_for_a_column_the_catalog_leaves_out() {
    let only = only_id_and_name();
    let run = |engine, sql: &str| check(engine, sql, &only, &catalog(), false);
    for sql in [
        "SELECT gen AS a, 1 AS gen FROM customers",
        "SELECT id, 1 AS gen FROM customers ORDER BY upper(gen)",
        "SELECT id FROM customers WHERE gen > 1 AND EXISTS (SELECT 1 AS gen)",
        "SELECT (SELECT max(gen) FROM (SELECT 1 AS gen) x) AS a FROM customers",
        "SELECT max(day) FROM customers",
    ] {
        assert!(run(DatabaseType::Sqlite, sql).is_err(), "{sql}");
    }
    for sql in [
        "SELECT upper(name) AS n FROM customers ORDER BY n",
        "SELECT total FROM (SELECT count(*) AS total FROM customers) x ORDER BY total",
        "WITH m AS (SELECT count(*) AS total FROM orders) SELECT max(total) FROM m WHERE EXISTS (SELECT id FROM customers)",
    ] {
        let result = run(DatabaseType::Sqlite, sql);
        assert!(result.is_ok(), "{sql}: {result:?}");
    }
    let dates = "SELECT datediff(day, name, name) AS d FROM customers";
    assert!(run(DatabaseType::SqlServer, dates).is_ok());
}

#[test]
fn numbers_and_odd_strings_do_not_name_hidden_objects() {
    for sql in [
        "SELECT 16423::regclass::text",
        "SELECT CAST(16423 AS regclass)",
        "SELECT regclass '16423'",
        "SELECT 10::regrole::text",
        "SELECT regrole '10'",
        "SELECT $$ x $$ FROM orders",
    ] {
        assert!(pg(sql).is_err(), "{sql}");
    }
    let server = |sql: &str| check(DatabaseType::SqlServer, sql, &scope(), &catalog(), false);
    assert!(server("SELECT db_name(5)").is_err());
    assert!(server("SELECT schema_name(5)").is_err());
    assert!(server("SELECT db_name()").is_ok());
}

#[test]
fn clickhouse_reads_a_name_after_in_as_a_table() {
    let run = |sql: &str| check(DatabaseType::ClickHouse, sql, &scope(), &catalog(), false);
    assert!(run("SELECT id FROM orders WHERE id IN (hr.salaries)").is_err());
    assert!(run("SELECT id FROM orders WHERE id IN (salaries)").is_err());
    assert!(run("SELECT id FROM orders WHERE id IN (1)").is_ok());
}

#[test]
fn a_change_cannot_copy_hidden_columns_to_where_they_show() {
    let change = |sql: &str| check_change(DatabaseType::Postgres, sql, &scope(), &catalog());
    for sql in [
        "INSERT INTO orders SELECT * FROM customers",
        "INSERT INTO orders (total) SELECT to_json(c) FROM customers c",
        "INSERT INTO orders (total) SELECT to_json(customers) FROM customers",
        "INSERT INTO orders TABLE customers",
        "INSERT INTO orders TABLE salaries",
        "UPDATE orders SET total = 0; SELECT pg_read_file('x')",
    ] {
        assert!(change(sql).is_err(), "{sql}");
    }
    assert!(change("INSERT INTO orders (id) SELECT c.id FROM customers c").is_ok());
    assert!(change("INSERT INTO orders SELECT * FROM orders").is_ok());
    let views = change("INSERT INTO orders (id) SELECT id FROM people").unwrap();
    assert_eq!(views, [("public".to_string(), "people".to_string())]);
}

#[test]
fn a_definition_that_names_something_hidden_is_noticed() {
    let hidden = |text: &str| mentions_hidden(text, &scope(), &catalog());
    assert!(hidden(
        "CREATE TABLE orders (id int REFERENCES hr.Salaries (id))"
    ));
    assert!(hidden(
        "CREATE TRIGGER t ON orders AS SELECT SSN FROM customers"
    ));
    assert!(!hidden(
        "CREATE TABLE orders (id int REFERENCES customers (id), salaries_note text)"
    ));
}

#[test]
fn tools_with_other_credentials_have_to_be_named() {
    let mut scope = AgentScope::default();
    assert!(tools::allowed(&scope, "list_tables"));
    assert!(!tools::allowed(&scope, "fabric_inventory"));
    assert!(!tools::allowed(&scope, "run_app_command"));
    scope.tools = vec!["get_schema_context".into(), "fabric_inventory".into()];
    assert!(tools::allowed(&scope, "fabric_inventory"));
    assert!(!tools::allowed(&scope, "list_tables"));
    assert!(!tools::allowed(&scope, "resource:ddl"));
}

/// The whole way of a call: rules, scope, catalog, view text and a real SQLite
/// file, up to the text the agent gets.
#[tokio::test]
async fn a_keyed_host_answers_within_the_scope_until_the_key_ends() {
    use std::sync::{Arc, Mutex};

    use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};

    use super::AgentGate;
    use crate::mcp::audit::AuditRecord;
    use crate::mcp::host::{AuditSink, McpHost, PolicySource, StoreSource};
    use crate::mcp::store_view::StoreView;

    struct Saved(ConnectionProfile);
    impl StoreSource for Saved {
        fn load(&self) -> Result<StoreView, String> {
            Ok(StoreView {
                profiles: vec![self.0.clone()],
                ..Default::default()
            })
        }
    }
    struct Rules;
    impl PolicySource for Rules {
        fn load(&self) -> McpPolicy {
            McpPolicy::default()
        }
    }
    struct Log(Arc<Mutex<Vec<AuditRecord>>>);
    impl AuditSink for Log {
        fn record(&self, record: AuditRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("shop.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch(
            "CREATE TABLE people (id INTEGER, name TEXT, remark TEXT);
             INSERT INTO people VALUES (1, 'visible-name', 'hidden-remark');
             CREATE VIEW labels AS SELECT id, remark AS label FROM people;
             CREATE TABLE payroll (id INTEGER, note TEXT);
             INSERT INTO payroll VALUES (1, 'hidden-payroll');",
        )
        .unwrap();
    let mut profile = ConnectionProfile::sql_login(
        "shop",
        file.to_string_lossy().as_ref(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "none".into(),
        },
    );
    profile.name = "shop".into();
    profile.database_type = DatabaseType::Sqlite;
    profile.database = Some("main".into());

    let mut scope = AgentScope {
        connections: ConnectionScope::Allow(vec![profile.id.0]),
        columns: vec![ColumnRule {
            table: "people".into(),
            allow: Vec::new(),
            deny: vec!["remark".into()],
        }],
        ..AgentScope::default()
    };
    scope.tables.allow = vec!["people".into(), "labels".into()];
    let store = HubStore::at(folder.path().join("hub"));
    let now = Utc::now();
    let (key, _) = store
        .create("Test", scope, Some(now + Duration::days(1)), now)
        .unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let host = McpHost::with_audit(
        crate::Services::new(),
        Arc::new(Saved(profile)),
        Arc::new(Rules),
        Arc::new(Log(log.clone())),
    )
    .with_agent(Arc::new(AgentGate::new(store.clone(), &key)));
    let ask = async |sql: &str| {
        host.run_readonly_query("shop", None, sql, None, None)
            .await
            .map(|answer| answer.text)
    };

    let people = ask("SELECT * FROM people").await.unwrap();
    assert!(people.contains("visible-name"), "{people}");
    assert!(!people.contains("hidden-remark"), "{people}");
    for sql in [
        "SELECT remark FROM people",
        "SELECT * FROM payroll",
        "SELECT * FROM labels",
    ] {
        let refused = ask(sql).await.unwrap_err();
        assert!(refused.starts_with("refused:"), "{sql}: {refused}");
        assert!(!refused.contains("hidden-"), "{sql}: {refused}");
    }
    store.revoke(key.id, now).unwrap();
    assert!(ask("SELECT id FROM people").await.is_err());

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 5);
    let ours = |record: &AuditRecord| record.agent.as_ref().is_some_and(|a| a.key == key.id);
    assert!(log.iter().all(ours));
}
