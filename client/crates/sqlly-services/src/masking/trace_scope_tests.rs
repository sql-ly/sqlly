//! Arrays read as tables, and names that more than one source has.

use super::trace_tests::{email_masked, names, table_rule};
use super::*;
use sqlly_core::DatabaseType::{
    self, BigQuery, ClickHouse, Databricks, DuckDb, Oracle, Postgres, Redshift, Snowflake,
    SqlServer, Sqlite,
};

#[track_caller]
fn expect(rule: &str, engine: DatabaseType, sql: &str, columns: &[&str], expected: &[bool]) {
    let own = match rule {
        "email" => email_masked(),
        rule if rule.contains('.') => table_rule(rule),
        rule => {
            let mut own = email_masked();
            own.include[0].pattern = rule.to_string();
            own
        }
    };
    let rules = MaskingRules::default();
    let traced = columns_for_ai_from(Some(engine), &rules, &own, sql, &names(columns));
    assert_eq!(traced.hide(true), expected, "{engine:?} {rule}\n{sql}");
}

// What the engines answer here is expected, not run on a server.
#[test]
fn an_array_of_a_table_in_scope_is_hidden_like_its_column() {
    for rule in ["addresses", "users.addresses"] {
        for engine in [BigQuery, Redshift, Databricks] {
            for sql in [
                "SELECT u.id, a.city FROM users u, u.addresses a",
                "SELECT u.id, city FROM users u, u.addresses a",
                "SELECT u.id, a.city FROM users u CROSS JOIN u.addresses a",
                "SELECT u.id, a.city FROM users u LEFT JOIN u.addresses a ON true",
                "SELECT u.id, a.* FROM users u, u.addresses a",
                "SELECT u.id, a FROM users u, u.addresses a",
                "SELECT u.id, addresses.city FROM users u, u.addresses",
                "SELECT users.id, a.city FROM app.users, users.addresses a",
                "SELECT users.id, a.city FROM app.users, app.users.addresses a",
                "SELECT u.id, p.street FROM users u, u.addresses a, a.places p",
                "SELECT u.id, (SELECT max(a.city) FROM u.addresses a) FROM users u",
                "WITH c AS (SELECT * FROM users) SELECT c.id, a.city FROM c, c.addresses a",
            ] {
                // Two sources without a qualifier: `id` may be of either.
                expect(rule, engine, sql, &["id", "city"], &[false, true]);
            }
            let sql = "SELECT * FROM users u, u.addresses a";
            expect(rule, engine, sql, &["addresses", "city"], &[true, true]);
            let sql = "SELECT * FROM (SELECT a.* FROM users u, u.addresses a) d";
            expect(rule, engine, sql, &["city"], &[true]);
        }
    }
}

#[test]
fn an_array_without_a_mask_is_shown_but_for_its_masked_fields() {
    let sql = "SELECT a.city, a.email FROM users u, u.addresses a";
    for rule in ["email", "addresses.email"] {
        expect(rule, BigQuery, sql, &["city", "email"], &[false, true]);
        let sql = "SELECT * FROM users u, u.addresses a";
        expect(
            rule,
            BigQuery,
            sql,
            &["id", "city", "email"],
            &[false, false, true],
        );
    }
    // Like `UNNEST`: which table the field belongs to is not known.
    expect(
        "contacts.email",
        BigQuery,
        sql,
        &["city", "email"],
        &[false, true],
    );
    // The metadata of the tables lists no fields.
    let rules = MaskingRules::default();
    let sql = "SELECT a.email AS x FROM users u, u.addresses a";
    let traced = columns_for_ai_from(Some(BigQuery), &rules, &email_masked(), sql, &names(&["x"]));
    assert_eq!(traced.hide(false), [true]);
}

/// `s.orders` may be a table of the schema `s` as well.
#[test]
fn a_schema_called_like_an_alias_keeps_its_rules() {
    let sql = "SELECT o.total, o.email FROM sales s, s.orders o";
    let columns = ["total", "email"];
    expect("orders.email", SqlServer, sql, &columns, &[false, true]);
    expect("email", SqlServer, sql, &columns, &[false, true]);
    expect("sales.note", SqlServer, sql, &columns, &[false, false]);
    let sql = "SELECT o.most_common_vals FROM sales s, s.pg_stats o";
    expect("email", Postgres, sql, &["most_common_vals"], &[true]);
    let sql = "SELECT o.total, o.email FROM app.users u, app.orders o";
    expect("addresses", SqlServer, sql, &columns, &[false, false]);
}

#[test]
fn the_arrays_of_other_engines_are_hidden() {
    for (engine, sql) in [
        (
            BigQuery,
            "SELECT u.id, a.city FROM users u, UNNEST(u.addresses) a",
        ),
        (
            Snowflake,
            "SELECT u.id, f.value FROM users u, LATERAL FLATTEN(input => u.addresses) f",
        ),
        (
            Snowflake,
            "SELECT u.id, f.value FROM users u, TABLE(FLATTEN(u.addresses)) f",
        ),
        (
            Oracle,
            "SELECT u.id, a.city FROM users u, TABLE(u.addresses) a",
        ),
        (
            Postgres,
            "SELECT u.id, a.city FROM users u, unnest(u.addresses) a",
        ),
        (
            Postgres,
            "SELECT u.id, a.city FROM users u CROSS JOIN LATERAL unnest(u.addresses) a",
        ),
        (
            DuckDb,
            "SELECT u.id, a.city FROM users u, unnest(u.addresses) a(city)",
        ),
        (
            Databricks,
            "SELECT u.id, a.city FROM users u, LATERAL explode(u.addresses) a",
        ),
        (
            Databricks,
            "SELECT id, city FROM users LATERAL VIEW explode(addresses) a AS city",
        ),
        (
            ClickHouse,
            "SELECT users.id, a.city FROM users ARRAY JOIN addresses AS a",
        ),
        (
            ClickHouse,
            "SELECT users.id, a.city FROM users LEFT ARRAY JOIN addresses AS a",
        ),
        (
            ClickHouse,
            "SELECT users.id, a.city FROM users INNER ARRAY JOIN addresses AS a",
        ),
        (
            ClickHouse,
            "SELECT users.id, a.city FROM users ARRAY JOIN users.addresses AS a",
        ),
        (
            ClickHouse,
            "SELECT users.id, addresses.city FROM users ARRAY JOIN addresses",
        ),
        (
            ClickHouse,
            "SELECT users.id, a.city FROM users ARRAY JOIN tags AS t, addresses AS a",
        ),
    ] {
        for rule in ["addresses", "users.addresses"] {
            let own = match rule {
                "addresses" => {
                    let mut own = email_masked();
                    own.include[0].pattern = rule.to_string();
                    own
                }
                rule => table_rule(rule),
            };
            let rules = MaskingRules::default();
            let columns = names(&["id", "city"]);
            let traced = columns_for_ai_from(Some(engine), &rules, &own, sql, &columns);
            assert!(traced.hide(true)[1], "{engine:?} {rule}\n{sql}");
        }
    }
    let sql = "SELECT * FROM users ARRAY JOIN addresses AS a";
    expect(
        "addresses",
        ClickHouse,
        sql,
        &["addresses", "a"],
        &[true, true],
    );
    let sql = "SELECT users.id, t.name FROM users ARRAY JOIN tags AS t";
    expect(
        "addresses",
        ClickHouse,
        sql,
        &["id", "name"],
        &[false, false],
    );
}

/// SQLite 3.51 gave the address of the outer `u` for the first.
#[test]
fn an_alias_used_twice_may_be_the_outer_one() {
    for sql in [
        "SELECT (SELECT u.email FROM notes u LIMIT 1) AS x FROM users u",
        "SELECT (SELECT max(u.email) FROM notes u) AS x FROM users u",
        "SELECT (SELECT u.email FROM (SELECT * FROM notes) u) AS x FROM users u",
        "SELECT (SELECT (SELECT u.email FROM notes u) FROM notes u) AS x FROM users u",
        "SELECT (SELECT u.email.part FROM notes u) AS x FROM users u",
    ] {
        expect("users.email", Sqlite, sql, &["x"], &[true]);
    }
    for sql in [
        "SELECT (SELECT u.note FROM notes u LIMIT 1) AS x FROM users u",
        "SELECT (SELECT u.email FROM (SELECT n.email FROM notes n) u) AS x FROM users u",
        "SELECT (SELECT u.note FROM notes u) AS x FROM (SELECT id FROM users) u",
        "SELECT (SELECT n.email FROM notes n) AS x FROM users u",
    ] {
        expect("users.email", Sqlite, sql, &["x"], &[false]);
    }
}

/// PostgreSQL keeps 63 bytes of a name. Expected, not run on a server.
#[test]
fn a_long_name_is_known_by_its_first_63_bytes() {
    for start in [
        "n".repeat(63),
        format!("{}é", "n".repeat(62)),
        "é".repeat(31),
    ] {
        let long = format!("{start}éxyz");
        let kept = &long[..long.floor_char_boundary(63)];
        let sql = format!(
            "SELECT * FROM (SELECT id, email AS {long}, city FROM users) d JOIN logs USING (id)"
        );
        let columns = ["id", kept, "city", "note"];
        expect(
            "users.email",
            Postgres,
            &sql,
            &columns,
            &[false, true, false, false],
        );
        for sql in [
            format!(
                "WITH RECURSIVE {long}(x, y) AS (SELECT 1, email FROM users
                 UNION ALL SELECT y, x FROM {kept}éz) SELECT x FROM {long}"
            ),
            // Another end, which is cut off as well.
            format!("SELECT {kept}éz AS x FROM (SELECT l.*, email AS {long} FROM users, logs l) d"),
            format!("SELECT {kept}éz AS x FROM users {long}"),
            format!("SELECT {kept}éz.email AS x FROM users {long}"),
            format!("WITH {long} AS (SELECT email AS y FROM users) SELECT y AS x FROM {kept}"),
        ] {
            expect("users.email", Postgres, &sql, &["x"], &[true]);
        }
    }
    let other = format!("{}a", "n".repeat(62));
    let sql = format!(
        "SELECT * FROM (SELECT id, email AS {}b FROM users) d JOIN logs USING (id)",
        "n".repeat(62)
    );
    expect(
        "users.email",
        Postgres,
        &sql,
        &["id", &other],
        &[false, false],
    );
}

/// SQLite 3.51 gave the columns of `c` twice: `id, x, y, id, x, y, note`.
#[test]
fn the_columns_of_two_sources_of_one_name_are_hidden() {
    let cte = "WITH c AS (SELECT id, email AS x, city AS y FROM users)";
    let from = "FROM c JOIN c USING (id, x, y) CROSS JOIN notes n";
    let sql = format!("{cte} SELECT c.*, n.* {from}");
    let columns = ["id", "x", "y", "id", "x", "y", "note"];
    expect("users.email", Sqlite, &sql, &columns, &[true; 7]);
    let sql = format!("{cte} SELECT * FROM (SELECT c.*, n.* {from}) d");
    let columns = ["id", "x", "y", "id:1", "x:1", "y:1", "note"];
    expect("users.email", Sqlite, &sql, &columns, &[true; 7]);
    // A changed table has more than one entry as well, and stays readable.
    let sql = "UPDATE users SET city = 'x' RETURNING users.*";
    let columns = ["id", "email", "city"];
    expect(
        "users.email",
        Postgres,
        sql,
        &columns,
        &[false, true, false],
    );
    // Once, in its order: then the position tells, whatever the name.
    let sql = "SELECT c.*, n.* FROM (SELECT id, email || '', city FROM users) c CROSS JOIN notes n";
    let columns = ["id", "email || ''", "city", "note"];
    expect(
        "users.email",
        Sqlite,
        sql,
        &columns,
        &[false, true, false, false],
    );
    let sql = format!("{cte} SELECT c.*, n.* FROM c CROSS JOIN notes n");
    let columns = ["id", "x", "y", "note"];
    expect(
        "users.email",
        Sqlite,
        &sql,
        &columns,
        &[false, true, false, false],
    );
}
