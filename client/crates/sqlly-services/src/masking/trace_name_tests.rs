//! Columns whose names the engine makes up or changes.

use super::trace_tests::{email_masked, names, table_rule};
use super::*;
use sqlly_core::DatabaseType::{
    self, BigQuery, ClickHouse, DuckDb, LanceDb, MySql, Oracle, Postgres, Snowflake, SqlServer,
    Sqlite,
};

/// Which of `columns` are hidden under the rule `email` and under `users.email`.
#[track_caller]
fn expect(engine: DatabaseType, sql: &str, columns: &[&str], expected: &[bool]) {
    for own in [email_masked(), table_rule("users.email")] {
        expect_under(&own, engine, sql, columns, expected);
    }
}

#[track_caller]
fn expect_under(
    own: &MaskingOverrides,
    engine: DatabaseType,
    sql: &str,
    columns: &[&str],
    expected: &[bool],
) {
    let rules = MaskingRules::default();
    let traced = columns_for_ai_from(Some(engine), &rules, own, sql, &names(columns));
    assert_eq!(traced.hide(true), expected, "{engine:?} {own:?}\n{sql}");
}

/// What engines call `CAST(email AS …)` when it has no alias.
const CASTS: &[(DatabaseType, &str, &str)] = &[
    // As SQLite 3.51 and DuckDB 2.0 answered.
    (Sqlite, "CAST(email AS CHAR)", "CAST(email AS CHAR)"),
    (DuckDb, "CAST(email AS CHAR)", "CAST(email AS VARCHAR)"),
    (DuckDb, "email::VARCHAR", "CAST(email AS VARCHAR)"),
    (
        DuckDb,
        "TRY_CAST(email AS VARCHAR)",
        "TRY_CAST(email AS VARCHAR)",
    ),
    // Expected, not run on a server. BigQuery refuses two columns of one name
    // in a subquery and may not let `f0_` out of one; that case is hidden anyway.
    (MySql, "CAST(email AS CHAR)", "CAST(email AS CHAR)"),
    (Snowflake, "CAST(email AS CHAR)", "CAST(EMAIL AS CHAR)"),
    (Snowflake, "email::TEXT", "EMAIL::TEXT"),
    (ClickHouse, "CAST(email AS String)", "CAST(email, 'String')"),
    (
        Oracle,
        "CAST(email AS VARCHAR2(9))",
        "CAST(EMAILASVARCHAR2(9))",
    ),
    (BigQuery, "CAST(email AS STRING)", "f0_"),
    (Postgres, "CAST(email AS TEXT)", "email"),
];

#[test]
fn a_column_named_after_its_expression_is_hidden() {
    for (engine, cast, name) in CASTS {
        let sql = |inner: &str| format!("SELECT `{name}` AS x, city FROM ({inner}) d");
        let inner = format!("SELECT t.*, {cast} FROM users t");
        // By its name, in the quotes of the engine.
        let quoted = match engine {
            MySql | BigQuery | ClickHouse => sql(&inner),
            _ => sql(&inner).replace('`', "\""),
        };
        expect(*engine, &quoted, &["x", "city"], &[true, false]);
        // By `*`, which gives it the name in the result.
        let all = ["id", "email", "city", *name];
        let hidden = [false, true, false, true];
        let star = format!("SELECT * FROM ({inner}) d");
        expect(*engine, &star, &all, &hidden);
        let cte = format!("WITH d AS ({inner}) SELECT * FROM d");
        expect(*engine, &cte, &all, &hidden);
        let deeper = format!("SELECT * FROM (SELECT * FROM ({inner}) d) e");
        expect(*engine, &deeper, &all, &hidden);
        // Between two `*` of the statement itself.
        let middle = format!("SELECT t.*, {cast}, l.* FROM users t CROSS JOIN logs l");
        let all = ["id", "email", "city", *name, "note"];
        expect(*engine, &middle, &all, &[false, true, false, true, false]);
    }
}

#[test]
fn a_column_without_a_name_is_hidden_on_sql_server() {
    let sql = "SELECT t.*, CAST(email AS varchar(9)), l.* FROM users t CROSS JOIN logs l";
    let columns = ["id", "email", "city", "", "note"];
    expect(SqlServer, sql, &columns, &[false, true, false, true, false]);
}

#[test]
fn other_expressions_without_an_alias_stay_hidden() {
    for (text, name) in [
        ("email || ''", "email || ''"),
        ("email + 0", "email + 0"),
        (
            "CASE WHEN email IS NULL THEN 1 END",
            "CASE WHEN email IS NULL THEN 1 END",
        ),
        ("(email)", "email:1"),
        ("(email)", "(email)"),
        ("((t.email))", "email:1"),
        ("CAST((email) AS CHAR)", "CAST((email) AS CHAR)"),
        (
            "CAST(CAST(email AS CHAR) AS CHAR)",
            "CAST(CAST(email AS CHAR) AS CHAR)",
        ),
        ("CAST(\"email\" AS CHAR)", "CAST(\"email\" AS CHAR)"),
    ] {
        let sql = format!("SELECT * FROM (SELECT t.*, {text} FROM users t) d");
        let rules = MaskingRules::default();
        for own in [email_masked(), table_rule("users.email")] {
            let columns = names(&["id", "email", "city", name]);
            let traced = columns_for_ai_from(Some(Sqlite), &rules, &own, &sql, &columns);
            assert!(traced.hide(true)[3], "{sql}");
        }
    }
}

#[test]
fn a_made_up_name_of_a_harmless_column_is_shown() {
    let sql = "SELECT * FROM (SELECT t.*, CAST(city AS CHAR) FROM users t) d";
    let columns = ["id", "email", "city", "CAST(city AS CHAR)"];
    expect(Sqlite, sql, &columns, &[false, true, false, false]);
    let sql = "SELECT * FROM (SELECT t.*, CAST(city AS STRING) FROM users t) d";
    let columns = ["id", "email", "city", "f0_"];
    expect(BigQuery, sql, &columns, &[false, true, false, false]);
    // Next to a hidden one, only plain names are known to be another column.
    let sql = "SELECT * FROM (SELECT t.*, CAST(email AS CHAR) FROM users t) d";
    for name in ["city", "Città", "address_2", "f0", "column_name", "phone1"] {
        let columns = ["id", "email", name, "CAST(email AS CHAR)"];
        let hidden = name == "f0";
        expect(Sqlite, sql, &columns, &[false, true, hidden, true]);
    }
}

/// The names of a set operation are those of its first part.
#[test]
fn a_union_hides_the_name_its_first_part_made_up() {
    let first = "SELECT CAST(email AS CHAR) FROM users UNION ALL SELECT city FROM users";
    let second = "SELECT city FROM users UNION ALL SELECT CAST(email AS CHAR) FROM users";
    for (union, name) in [(first, "CAST(email AS CHAR)"), (second, "city")] {
        for engine in [Sqlite, MySql, DuckDb] {
            let sql = format!("SELECT * FROM users CROSS JOIN ({union}) d");
            expect(engine, &sql, &["id", name], &[false, true]);
        }
    }
    let except = second.replace("UNION ALL", "EXCEPT");
    let sql = format!("SELECT * FROM logs CROSS JOIN ({except}) d");
    expect(Sqlite, &sql, &["id", "city"], &[false, true]);
}

#[test]
fn a_name_made_up_in_a_view_is_hidden() {
    for name in [
        "CAST(email AS CHAR)",
        "(email || '')",
        "email::text",
        "CASE WHEN email IS NULL THEN 1 END",
    ] {
        let rules = MaskingRules::default();
        for own in [email_masked(), table_rule("users.email")] {
            let sql = "SELECT * FROM a_view";
            let columns = names(&["id", name, "count(*)", "email address book"]);
            let traced = columns_for_ai_from(Some(Sqlite), &rules, &own, sql, &columns);
            // No column of the view has a mask, as far as its metadata says.
            assert_eq!(traced.hide(false), [false, true, false, false], "{name}");
        }
    }
}

#[test]
fn what_an_insert_returns_under_a_made_up_name_is_hidden() {
    let sql = "INSERT INTO users SELECT 2, 'a', 'b' RETURNING *, CAST(email AS CHAR), users.*";
    let columns = ["id", "email", "city", "CAST(email AS CHAR)", "id"];
    expect(Sqlite, sql, &columns, &[false, true, false, true, false]);
}

/// A subquery that has no `email` leaves the name to the query around it.
#[test]
fn a_name_the_subquery_only_may_have_is_looked_up_outside() {
    // As SQLite 3.51 and DuckDB 2.0 answered: the address, each time.
    for inner in [
        "SELECT 1",
        "SELECT CAST(note AS CHAR) FROM logs",
        "SELECT CAST(l.email AS CHAR) FROM logs l",
    ] {
        let sql = format!("SELECT (SELECT email FROM ({inner}) d) AS x FROM users");
        for engine in [Sqlite, DuckDb] {
            expect_under(&table_rule("users.email"), engine, &sql, &["x"], &[true]);
        }
    }
    for inner in [
        "SELECT l.email FROM logs l",
        "SELECT CAST(l.note AS CHAR) AS email FROM logs l",
    ] {
        let sql = format!("SELECT (SELECT email FROM ({inner}) d) AS x FROM users");
        expect_under(&table_rule("users.email"), Sqlite, &sql, &["x"], &[false]);
    }
}

/// The name of a subquery is its whole row when no column is surely called so.
#[test]
fn a_row_with_a_made_up_name_in_it_is_hidden() {
    // DuckDB 2.0 gave the row, with the address in it, for the first two.
    for inner in [
        "SELECT 1, email FROM users",
        "SELECT CAST(d AS VARCHAR), email FROM users",
        "SELECT count(*), max(email) FROM users",
    ] {
        let sql = format!("SELECT d AS x FROM ({inner}) d");
        for engine in [DuckDb, Postgres] {
            expect(engine, &sql, &["x"], &[true]);
        }
    }
    for inner in [
        "VALUES (1), (2)",
        "SELECT 1, city FROM users",
        "SELECT city AS d, email FROM users",
    ] {
        let sql = format!("SELECT d AS x FROM ({inner}) d");
        expect(DuckDb, &sql, &["x"], &[false]);
    }
    // As before: a row whose columns all have other names is not followed.
    let sql = "SELECT d AS x FROM (SELECT city, id FROM users) d
               CROSS JOIN (SELECT city AS d FROM users) e";
    expect(DuckDb, sql, &["x"], &[true]);
}

#[test]
fn an_exempt_column_stays_readable_under_a_made_up_name() {
    let own = MaskingOverrides {
        exclude: email_masked().include,
        ..table_rule("users.phone")
    };
    let rules = MaskingRules {
        patterns: vec![email_masked().include.remove(0)],
        ..MaskingRules::default()
    };
    let sql = "SELECT * FROM (SELECT t.*, CAST(email AS CHAR) FROM users t) d";
    for (name, hidden) in [
        ("CAST(email AS CHAR)", false),
        ("CAST(phone AS CHAR)", true),
    ] {
        let columns = names(&["id", "email", name]);
        let traced = columns_for_ai_from(Some(Sqlite), &rules, &own, sql, &columns);
        assert_eq!(traced.hide(true), [false, false, hidden], "{name}");
    }
}

/// Engines name a field of a column in many ways.
#[test]
fn a_field_without_an_alias_is_hidden() {
    let sql = "SELECT * FROM (SELECT payload.email, t.* FROM docs t) d";
    for name in [
        "email",
        "payload.email",
        "t.payload[email]",
        "tupleElement(payload, 1)",
    ] {
        expect(ClickHouse, sql, &[name, "id"], &[true, false]);
    }
}

#[test]
fn a_counter_on_a_counter_is_hidden() {
    let two = "SELECT u.email, l.email, u.city FROM users u CROSS JOIN logs l";
    // The numbers DuckDB 2.0 and SQLite 3.51 gave.
    for (engine, four) in [
        (DuckDb, ["email", "email_1", "email_2", "email_1_1"]),
        (Sqlite, ["email", "email:1", "email:2", "email:3"]),
    ] {
        let sql = format!("SELECT * FROM (SELECT * FROM ({two}) a CROSS JOIN ({two}) b) z");
        let columns = [four[0], four[1], "city", four[2], four[3], "city_1"];
        let hidden = [true, true, false, true, true, false];
        expect_under(&email_masked(), engine, &sql, &columns, &hidden);
        // Every second one comes from `logs`.
        let hidden = [true, false, false, true, false, false];
        expect_under(&table_rule("users.email"), engine, &sql, &columns, &hidden);
        // Out of order, so that only the name tells.
        let sql = format!(
            "SELECT \"{}\" AS x, \"{}\" AS y, \"city_1\" AS z
             FROM (SELECT * FROM ({two}) a CROSS JOIN ({two}) b) z",
            four[1], four[3]
        );
        expect(engine, &sql, &["x", "y", "z"], &[true, true, false]);
        let sql = format!(
            "SELECT \"{}\" AS x, \"id_1\" AS y
             FROM (SELECT a.*, b.*, n.* FROM ({two}) a CROSS JOIN ({two}) b CROSS JOIN notes n) z",
            four[3]
        );
        expect(engine, &sql, &["x", "y"], &[true, false]);
        // The columns of tables, which `*` numbers in the same way.
        let sql = format!(
            "SELECT \"{}\" AS x, \"city_1_1\" AS y
             FROM (SELECT * FROM users a JOIN users b USING (id) JOIN users c USING (id)) z",
            four[3]
        );
        expect(engine, &sql, &["x", "y"], &[true, false]);
    }
}

#[test]
fn a_name_with_its_table_in_front_is_hidden() {
    let sql = "SELECT `u.email` AS x, `u.city` AS y
               FROM (SELECT u.email, u.city, l.* FROM users u CROSS JOIN logs l) d";
    expect(ClickHouse, sql, &["x", "y"], &[true, false]);
    let sql = "SELECT * FROM (SELECT u.email, l.* FROM users u CROSS JOIN logs l) d";
    for name in ["u.email", "b.email", "u.email_1"] {
        expect(
            ClickHouse,
            sql,
            &[name, "l.id", "l.note"],
            &[true, false, false],
        );
    }
    let sql = "SELECT * FROM (SELECT * FROM users b CROSS JOIN logs l) d";
    expect(ClickHouse, sql, &["b.email", "b.city"], &[true, false]);
    // The rows of a Lance query come with their names only.
    let rules = MaskingRules::default();
    let sql = "SELECT CAST(email AS VARCHAR), COUNT(*) FROM users";
    let columns = names(&["users.email", "CAST(users.email AS Utf8)"]);
    let own = table_rule("users.email");
    let traced = columns_for_ai_by_name(LanceDb, &rules, &own, sql, &columns);
    assert_eq!(traced.hide(true), [true, true]);
}

#[test]
fn the_name_oracle_gives_a_joined_column_is_hidden() {
    for name in ["QCSJ_C000000000300000", "qcsj_c0000000003"] {
        let sql = "SELECT * FROM (SELECT * FROM users u JOIN logs l ON u.id = l.id) d";
        expect(Oracle, sql, &[name, "CITY"], &[true, false]);
        let sql = "SELECT * FROM (SELECT u.*, 1, l.* FROM users u JOIN logs l ON u.id = l.id) d";
        expect(Oracle, sql, &[name, "CITY"], &[true, false]);
    }
    let sql = "SELECT * FROM users u JOIN logs l ON u.id = l.id";
    expect(Oracle, sql, &["QCSJ_CODE", "QCSJ_C"], &[false, false]);
}

#[test]
fn a_name_with_very_many_counters_is_hidden() {
    let long = format!("email{}", "_1".repeat(1_000));
    let sql = "SELECT * FROM (SELECT u.*, l.email FROM users u CROSS JOIN logs l) d";
    expect(DuckDb, sql, &[&long, "city"], &[true, false]);
}

/// Chart and transform settings name columns as the result shows them.
#[test]
fn settings_know_a_column_by_its_numbered_name() {
    let rules = MaskingRules::default();
    let columns = names(&["email_1", "email_1_1", "city_1_1"]);
    let hidden = settings_columns(None, &rules, &email_masked(), &[], &[], &[], &columns);
    assert_eq!(hidden, [true, true, false]);
}
