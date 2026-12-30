//! A data change in parentheses belongs to the statement around it, and two
//! statements never become one, however they are separated.

use sqlly_lang::seclex::execution_units;
use sqlly_lang::sqllex::{
    StreamSplitter, nested_changes, split_statement_tokens, split_statements,
};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use Dialect::{Postgres, SqlServer, Sqlite};

const WHOLE: &[(Dialect, &str)] = &[
    (
        Postgres,
        "WITH a AS (UPDATE t SET note = 'first' WHERE id = 2 RETURNING id) UPDATE t SET note = 'changed' WHERE id = 1",
    ),
    (
        Postgres,
        "WITH a AS (DELETE FROM t RETURNING *) SELECT count(*) FROM a",
    ),
    (
        Postgres,
        "WITH a AS (\n  -- a note\n  /* and another */ DELETE FROM t RETURNING *\n)\nSELECT count(*) FROM a",
    ),
    (
        Postgres,
        "WITH a AS MATERIALIZED (DELETE FROM t RETURNING *) SELECT count(*) FROM a",
    ),
    (
        Postgres,
        "WITH a AS NOT MATERIALIZED (DELETE FROM t RETURNING *) SELECT count(*) FROM a",
    ),
    (
        Postgres,
        "WITH a AS (INSERT INTO t VALUES (1) RETURNING id), b AS (DELETE FROM u RETURNING id), c AS (MERGE INTO v USING s ON v.id = s.id WHEN MATCHED THEN UPDATE SET x = 1 WHEN NOT MATCHED THEN INSERT VALUES (1) RETURNING v.id) SELECT * FROM a, b, c",
    ),
    (
        Postgres,
        "WITH a AS (WITH b AS (SELECT 1 AS id) UPDATE t SET x = 1 FROM b WHERE t.id = b.id RETURNING t.id) SELECT count(*) FROM a",
    ),
    (
        Postgres,
        "WITH a AS (WITH b AS (DELETE FROM u RETURNING id), c AS (SELECT 1) INSERT INTO t SELECT id FROM b RETURNING id) DELETE FROM v USING a WHERE v.id = a.id",
    ),
    (
        Postgres,
        "WITH a AS (INSERT INTO t (id, n) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET n = 3 RETURNING id) SELECT * FROM a",
    ),
    (
        Postgres,
        "INSERT INTO t (id, n) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET n = 3",
    ),
    (
        Postgres,
        "WITH a AS (UPDATE t SET note = 'a ) DELETE (' WHERE n = $$ ) UPDATE ( $$ /* ) */ RETURNING id) DELETE FROM u",
    ),
    (
        Postgres,
        "CREATE RULE r AS ON DELETE TO t DO ALSO (INSERT INTO log VALUES (1); UPDATE u SET x = 1)",
    ),
    (
        Postgres,
        "WITH RECURSIVE a AS (SELECT 1 AS id UNION ALL SELECT id + 1 FROM a) SEARCH DEPTH FIRST BY id SET o SELECT * FROM a",
    ),
    (
        Postgres,
        "WITH RECURSIVE a AS (SELECT 1 AS id UNION ALL SELECT id + 1 FROM a) CYCLE id SET c USING p DELETE FROM t",
    ),
    (Postgres, "COPY (DELETE FROM t RETURNING *) TO STDOUT"),
    (
        Postgres,
        "EXPLAIN WITH a AS (DELETE FROM t RETURNING *) SELECT count(*) FROM a",
    ),
    (Postgres, "WITH 1 AS x, 2 AS y SELECT x, y"),
    (
        SqlServer,
        "INSERT INTO log SELECT id FROM (MERGE t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = 1 WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id) WHEN NOT MATCHED BY SOURCE THEN DELETE OUTPUT inserted.id) AS x",
    ),
    (
        SqlServer,
        "INSERT INTO log SELECT id FROM (DELETE FROM t OUTPUT deleted.id) AS x WHERE id > 1",
    ),
    (
        SqlServer,
        "INSERT INTO log (id) SELECT id FROM (UPDATE TOP (5) t SET x = 1 OUTPUT inserted.id) AS x",
    ),
    (
        SqlServer,
        "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = 1 WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id)",
    ),
    (SqlServer, "INSERT INTO t SELECT id FROM u"),
    (
        Sqlite,
        "CREATE TRIGGER r AFTER DELETE ON t BEGIN INSERT INTO log VALUES (1); UPDATE u SET x = (SELECT 1); END",
    ),
];

/// Statements that follow each other without a separator. As before the rule
/// above existed, also where a parenthesis was never closed.
const APART: &[(Dialect, &[&str])] = &[
    (
        SqlServer,
        &[
            "SELECT 1",
            "UPDATE t SET x = 1",
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO t VALUES (1)",
            "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
        ],
    ),
    (
        SqlServer,
        &["SELECT COUNT(", "UPDATE t SET x = 1 WHERE id = 1"],
    ),
    (
        SqlServer,
        &["SELECT COUNT( FROM t", "INSERT INTO u VALUES (1)"],
    ),
    (Postgres, &["SELECT COUNT(", "DELETE FROM t WHERE id = 1"]),
    (
        Postgres,
        &["SELECT * FROM t WHERE id IN (", "UPDATE t SET x = 1"],
    ),
    (Postgres, &["INSERT INTO t (", "DELETE FROM u WHERE id = 1"]),
    (
        Postgres,
        &["INSERT INTO t VALUES (1), (", "UPDATE u SET x = 1"],
    ),
    (
        Postgres,
        &["WITH a AS (SELECT 1 AS x", "UPDATE t SET x = 1"],
    ),
    (Postgres, &["WITH a AS (SELECT f(1)", "UPDATE t SET x = 1"]),
    (Postgres, &["SELECT * FROM (SELECT 1 AS a", "DELETE FROM t"]),
    (
        Postgres,
        &[
            "WITH a AS (SELECT 1 AS x) SELECT x FROM a",
            "UPDATE t SET x = 1",
        ],
    ),
    (
        Postgres,
        &["WITH a AS (SELECT 1 AS x) TABLE a", "UPDATE t SET x = 1"],
    ),
    (
        SqlServer,
        &[
            "WITH a AS (SELECT 1 AS x) UPDATE t SET x = 1",
            "UPDATE t SET x = 2",
            "SELECT 1",
        ],
    ),
    (
        SqlServer,
        &["DECLARE @x int = (SELECT 1)", "UPDATE t SET x = @x"],
    ),
    (
        SqlServer,
        &["SELECT a FROM (SELECT 1 AS a) AS d", "DELETE FROM t"],
    ),
    (SqlServer, &["SELECT CAST(1 AS int)", "UPDATE t SET x = 1"]),
    (SqlServer, &["SELECT * FROM f(1)", "UPDATE t SET x = 1"]),
    (SqlServer, &["EXEC p", "DELETE FROM t"]),
    (Postgres, &["SELECT 'AS ('", "UPDATE t SET x = 1"]),
    (Postgres, &["SELECT 1 /* AS ( */", "UPDATE t SET x = 1"]),
    (Postgres, &["SELECT $$ FROM ( $$", "UPDATE t SET x = 1"]),
    (Postgres, &["SELECT \"AS (\"", "UPDATE t SET x = 1"]),
];

fn pieces(sql: &str, dialect: Dialect) -> Vec<String> {
    let text: Vec<String> = split_statements(sql, dialect)
        .iter()
        .map(|slice| slice.text.to_string())
        .collect();
    let runs = split_statement_tokens(sql, dialect);
    assert_eq!(runs.len(), text.len(), "{dialect:?}: {sql}");
    text
}

#[test]
fn a_change_in_parentheses_stays_in_its_statement() {
    let mut cut = Vec::new();
    for (dialect, sql) in WHOLE {
        // A line comment would end earlier in the second form.
        let lines = sql.replace(' ', if sql.contains("--") { "  " } else { "\n" });
        for text in [sql.to_string(), lines, sql.to_lowercase()] {
            let script = format!("SELECT 0;\n{text};\nSELECT 9");
            let found = pieces(&script, *dialect);
            if found != ["SELECT 0", &text, "SELECT 9"] {
                cut.push(format!("{dialect:?}: {found:?}"));
            }
        }
    }
    assert!(cut.is_empty(), "{} cut:\n{}", cut.len(), cut.join("\n"));
}

#[test]
fn statements_without_a_separator_stay_apart() {
    let mut wrong = Vec::new();
    for (dialect, statements) in APART {
        for gap in ["\n", "\n\n-- next\n"] {
            let script = statements.join(gap);
            let starts: Vec<usize> = split_statements(&script, *dialect)
                .iter()
                .map(|slice| slice.span.start)
                .collect();
            let mut at = 0;
            let wanted: Vec<usize> = statements
                .iter()
                .map(|statement| {
                    let start = at;
                    at += statement.len() + gap.len();
                    start
                })
                .collect();
            if starts != wanted {
                wrong.push(format!(
                    "{dialect:?}: {script:?}: {starts:?}, not {wanted:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The statement after a change in parentheses is one of its own.
#[test]
fn what_follows_a_change_in_parentheses_stays_apart() {
    for first in [
        "WITH a AS (DELETE FROM t RETURNING *) SELECT 1",
        "INSERT INTO log SELECT id FROM (DELETE FROM t OUTPUT deleted.id) AS x",
    ] {
        for next in [
            "UPDATE u SET x = 1",
            "DELETE FROM u",
            "INSERT INTO u VALUES (1)",
        ] {
            for dialect in [Postgres, SqlServer, Sqlite] {
                let script = format!("{first}\n{next}");
                assert_eq!(pieces(&script, dialect), [first, next], "{dialect:?}");
            }
        }
    }
}

/// A parenthesis that is still being typed takes nothing: what follows it is
/// cut as if it could not hold a change, at each change and each semicolon.
#[test]
fn an_open_parenthesis_does_not_join_what_follows() {
    for open in [
        "WITH a AS (",
        "WITH a AS MATERIALIZED (",
        "WITH a AS (WITH b AS (SELECT 1)",
        "SELECT * FROM (",
        "SELECT CAST(x AS (",
        "CREATE TABLE t (a int, b AS (",
        "SELECT EXTRACT(year FROM (",
        "INSERT INTO log SELECT id FROM (",
        "SELECT COUNT(",
    ] {
        // A definition is one statement up to its semicolon.
        let created = open.starts_with("CREATE");
        for dialect in [Postgres, SqlServer, Sqlite] {
            let script = format!(
                "{open}\nUPDATE t SET x = 1 WHERE id IN (1, 2);\nSELECT f(2);\nDELETE FROM u WHERE id = 1;\nDROP TABLE v"
            );
            let found = pieces(&script, dialect);
            if created {
                assert_eq!(found, [script.as_str()], "{dialect:?}");
                continue;
            }
            let wanted = [
                open,
                "UPDATE t SET x = 1 WHERE id IN (1, 2)",
                "SELECT f(2)",
                "DELETE FROM u WHERE id = 1",
                "DROP TABLE v",
            ];
            assert_eq!(found, wanted, "{dialect:?}");
        }
    }
}

/// Closed or not, a parenthesis elsewhere holds no change: an editor that
/// closes it while the call is being typed must not join the next statement.
#[test]
fn a_change_in_the_parentheses_of_a_call_is_cut_as_before() {
    for open in [
        "SELECT COUNT(",
        "SELECT * FROM t WHERE id IN (",
        "INSERT INTO t (",
    ] {
        for dialect in [Postgres, SqlServer, Sqlite] {
            let change = "DELETE FROM u WHERE id = 1\n)";
            let found = pieces(&format!("{open}\n{change};\nSELECT 2"), dialect);
            assert_eq!(found, [open, change, "SELECT 2"], "{dialect:?}");
        }
    }
}

/// `GO` ends the batch, and with it a parenthesis that was never closed.
#[test]
fn go_ends_an_open_parenthesis() {
    let script = "SELECT COUNT(\nGO\nSELECT 1;\nSELECT 2;\nWITH a AS (\nGO\nDELETE FROM t WHERE id IN (1)\nGO\nSELECT 3; SELECT 4";
    assert_eq!(
        pieces(script, SqlServer),
        [
            "SELECT COUNT(",
            "SELECT 1",
            "SELECT 2",
            "WITH a AS (",
            "DELETE FROM t WHERE id IN (1)",
            "SELECT 3",
            "SELECT 4",
        ]
    );
}

/// What a script file sends, and what the drivers that take one statement at
/// a time send, are whole statements too.
#[test]
fn scripts_and_drivers_send_whole_statements() {
    let whole =
        "WITH a AS (UPDATE t SET x = 1 WHERE id = 2 RETURNING id) UPDATE t SET x = 2 WHERE id = 1";
    let merge = "INSERT INTO log SELECT id FROM (MERGE t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = 1 OUTPUT inserted.id) AS x";
    for db in [
        DatabaseType::Postgres,
        DatabaseType::SqlServer,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
        DatabaseType::LibSql,
        DatabaseType::DuckDb,
        DatabaseType::Redshift,
        DatabaseType::ClickHouse,
        DatabaseType::Snowflake,
    ] {
        for sql in [whole, merge] {
            let script = format!("SELECT 0;\n{sql};\n");
            for chunk in [1, 7, 4096] {
                let mut splitter = StreamSplitter::new(db.family()).for_database(db);
                let mut out = Vec::new();
                for part in script.as_bytes().chunks(chunk) {
                    splitter.push(std::str::from_utf8(part).unwrap(), &mut out);
                }
                splitter.finish(&mut out).unwrap();
                let sent: Vec<&str> = out
                    .iter()
                    .map(|unit| unit.text.trim().trim_end_matches(';'))
                    .filter(|text| !text.is_empty())
                    .collect();
                // SQL Server gets the batch, all of it.
                if sent.len() == 1 {
                    assert_eq!(sent, [script.trim().trim_end_matches(';')], "{db:?}");
                } else {
                    assert_eq!(sent, ["SELECT 0", sql], "{db:?}");
                }
            }
            for unit in execution_units(&script, db) {
                assert!(
                    unit.text.trim() == "SELECT 0" || unit.text.contains(sql),
                    "{db:?}: {}",
                    unit.text
                );
            }
        }
    }
}

#[test]
fn nested_changes_are_what_the_parentheses_hold() {
    let found = |sql: &str, dialect: Dialect| -> Vec<String> {
        nested_changes(sql, dialect)
            .iter()
            .map(|span| sql[span.start..span.end].to_string())
            .collect()
    };
    for (dialect, sql, changes) in [
        (
            Postgres,
            "WITH a AS ( DELETE FROM t RETURNING * ) SELECT 1",
            vec!["DELETE FROM t RETURNING *"],
        ),
        (
            Postgres,
            "WITH a AS (WITH b AS (DELETE FROM u) UPDATE t SET x = (1)) SELECT 1",
            vec![
                "WITH b AS (DELETE FROM u) UPDATE t SET x = (1)",
                "DELETE FROM u",
            ],
        ),
        (
            Postgres,
            "WITH a AS (UPDATE t SET x = 1",
            vec!["UPDATE t SET x = 1"],
        ),
        (
            SqlServer,
            "INSERT INTO l SELECT i FROM (DELETE t OUTPUT deleted.i) AS x",
            vec!["DELETE t OUTPUT deleted.i"],
        ),
        (
            Postgres,
            "COPY (DELETE FROM t RETURNING *) TO STDOUT",
            vec!["DELETE FROM t RETURNING *"],
        ),
        (
            Postgres,
            "SELECT f(update), g(\"delete\"), '(DELETE FROM t)' /* (DELETE FROM t) */",
            vec![],
        ),
        (Dialect::MySql, "SELECT (INSERT('abc', 1, 1, 'x'))", vec![]),
        (Postgres, "DELETE FROM t WHERE id IN (SELECT 1)", vec![]),
    ] {
        assert_eq!(found(sql, dialect), changes, "{dialect:?}: {sql}");
    }
}
