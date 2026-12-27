//! The rule every AI route shares. Each route also runs [`cases`] in its own
//! tests.

use super::trace::MAX_TOKENS;
use super::*;
use sqlly_core::DatabaseType;

#[path = "trace_cases.rs"]
pub(crate) mod cases;
use cases::{HARMLESS, LEAKS, reads_of_a_masked_column};

/// Statements with one column, `x`, that name the table `users` in a string.
/// Its column `email` is masked by a rule for that table.
const TABLES_IN_STRINGS: &[&str] = &[
    "database('d').table('users') | project x = email",
    "cluster('c').database('d').table(\"users\") | project x = email",
    "let u = table('users'); u | project x = email",
    "let n = 'users'; table(n) | project x = email",
    "let f = (T: (*)) { T | project x = email }; table('users') | where id > 1 | invoke f()",
    "let x = T | project email; union table('users'), logs | project x = email",
    "union table('users'), logs | project x = email",
    "logs | join (table('users')) on id | project x = email",
    "external_table('users') | project x = email",
    "materialized_view('users') | project x = email",
    "stored_query_result('users') | project x = email",
    "database('d').users | project x = email",
    "union us* | project x = email",
    "union * | project x = email",
    "union withsource=T kind=outer * | project x = email",
    "union (logs | where a > 1), us* | project x = email",
    "logs | union us* | project x = email",
    "logs | join (union us*) on id | project x = email",
    "table('us*') | project x = email",
    "database('d').table('us*') | project x = email",
    "union database('*').users | project x = email",
    "let n = 'us*'; table(n) | project x = email",
    "search 'a' | project x = email",
    "search in (us*) 'a' | project x = email",
    "logs | project x = email | union (table('users')) | extend y = bag[k]",
    "logs | project x = email | union (users) | extend y = bag[k]",
    "database('d').['users'] | project x = email",
];

/// A Kusto condition with `count` different words.
fn long_condition(count: usize) -> String {
    let parts: Vec<String> = (0..count).map(|n| format!("a{n}")).collect();
    format!("id in ({})", parts.join(", "))
}

/// [`TABLES_IN_STRINGS`], and long queries that name the table late.
pub(crate) fn leaks_of_a_table_rule() -> Vec<String> {
    let long = long_condition(300);
    TABLES_IN_STRINGS
        .iter()
        .map(|sql| sql.to_string())
        .chain([
            format!("logs | where {long} | join kind=inner (users | where id > 1) on id | project x = email"),
            format!("logs | where {long} | join (table('users')) on id | project x = email"),
            format!("logs | project x = email, id | where {long}\n| union users"),
            format!("logs | project x = email, id | where {long}\n| union table('users')"),
            format!("logs | where {}\n| project x = city", long_condition(600)),
        ])
        .collect()
}

/// `users.email`, or whatever `pattern` says, is masked.
pub(crate) fn table_rule(pattern: &str) -> MaskingOverrides {
    MaskingOverrides {
        include: vec![MaskRule {
            pattern: pattern.into(),
            scope: RuleScope::TableDotColumn,
        }],
        exclude: vec![],
    }
}

pub(crate) fn email_masked() -> MaskingOverrides {
    MaskingOverrides {
        include: vec![MaskRule {
            pattern: "email".into(),
            scope: RuleScope::ColumnName,
        }],
        exclude: vec![],
    }
}

pub(crate) fn names(columns: &[&str]) -> Vec<String> {
    columns.iter().map(|name| name.to_string()).collect()
}

fn hidden(overrides: &MaskingOverrides, sql: &str, columns: &[&str]) -> Vec<bool> {
    columns_for_ai(&MaskingRules::default(), overrides, sql, &names(columns)).hide(true)
}

#[test]
fn a_renamed_masked_column_is_hidden() {
    for (sql, columns) in LEAKS {
        let hidden = hidden(&email_masked(), sql, columns);
        assert_eq!(hidden.last(), Some(&true), "{sql}: {hidden:?}");
    }
}

/// Agent mode and MCP ask about the tables found, so none may be left out.
#[test]
fn a_table_read_anywhere_is_found_or_the_tables_are_unknown() {
    let statements = reads_of_a_masked_column();
    let mut parsed = 0;
    for sql in &statements {
        assert_eq!(hidden(&email_masked(), sql, &["x"]), [true], "{sql}");
        let columns = names(&["x"]);
        let traced = columns_for_ai(&MaskingRules::default(), &email_masked(), sql, &columns);
        let users = |tables: Vec<(Option<String>, String)>| {
            tables.iter().any(|(_, table)| table == "users")
        };
        assert!(traced.tables.is_none_or(users), "{sql}");
        let dialects: [&dyn sqlparser::dialect::Dialect; 3] = [
            &sqlparser::dialect::PostgreSqlDialect {},
            &sqlparser::dialect::BigQueryDialect {},
            &sqlparser::dialect::GenericDialect {},
        ];
        parsed += usize::from(
            dialects
                .iter()
                .any(|dialect| sqlparser::parser::Parser::parse_sql(*dialect, sql).is_ok()),
        );
    }
    // One that does not parse is hidden as a whole and proves nothing.
    assert!(parsed * 10 >= statements.len() * 9, "{parsed}");
}

#[test]
fn a_column_traced_to_unmasked_ones_is_not_hidden() {
    for (sql, columns) in HARMLESS {
        let hidden = hidden(&email_masked(), sql, columns);
        assert!(!hidden.contains(&true), "{sql}: {hidden:?}");
    }
}

#[test]
fn columns_out_of_order_are_matched_by_name() {
    let by_name = |sql: &str, columns: &[&str]| {
        let rules = MaskingRules::default();
        columns_for_ai_by_name(&rules, &email_masked(), sql, &names(columns)).hide(true)
    };
    let sql = "SELECT id AS z, email AS a FROM users";
    assert_eq!(by_name(sql, &["a", "z"]), [true, false]);
    let sql = "SELECT id, upper(email) FROM users";
    assert_eq!(by_name(sql, &["id", "upper(users.email)"]), [true, true]);
}

#[test]
fn nothing_is_hidden_when_no_mask_can_apply() {
    let off = MaskingRules {
        enabled: false,
        ..MaskingRules::default()
    };
    let none = MaskingRules {
        enabled: true,
        patterns: vec![],
    };
    for (sql, columns) in LEAKS {
        let columns = names(columns);
        let own = MaskingOverrides::default();
        for (rules, own) in [(&off, &email_masked()), (&none, &own)] {
            let hidden = columns_for_ai(rules, own, sql, &columns).hide(true);
            assert!(!hidden.contains(&true), "{sql}");
        }
    }
    // The tables are known and have no masked column.
    let sql = "SELECT max(id::text) AS m, to_json(t) AS j FROM t";
    let traced = columns_for_ai(
        &MaskingRules::default(),
        &email_masked(),
        sql,
        &names(&["m", "j"]),
    );
    assert_eq!(traced.tables, Some(vec![(None, "t".to_string()); 13]));
    assert_eq!(traced.clone().hide(false), [false, false]);
    assert_eq!(traced.hide(true), [false, true]);
}

#[test]
fn a_table_rule_counts_for_its_table() {
    let rule = table_rule;
    let sql = "SELECT u.email AS x, s.email AS y FROM public.users u JOIN shops s ON s.id = u.id";
    for pattern in [
        "users.email",
        "public.users.email",
        r"/^users\.email$/",
        r"/^public\.users\.email$/",
    ] {
        assert_eq!(
            hidden(&rule(pattern), sql, &["x", "y"]),
            [true, false],
            "{pattern}"
        );
    }
    let bare = "SELECT u.email AS x FROM users u";
    for pattern in ["public.users.email", r"/^public\.users\.email$/", "users.*"] {
        assert_eq!(hidden(&rule(pattern), bare, &["x"]), [true], "{pattern}");
    }
    assert_eq!(hidden(&rule("users.*"), bare, &["other"]), [true]);
    for sql in leaks_of_a_table_rule() {
        for pattern in ["users.email", "users.*", r"/^users\.email$/"] {
            assert_eq!(hidden(&rule(pattern), &sql, &["x"]), [true], "{sql}");
        }
    }
    // A star elsewhere is no table.
    for sql in [
        "logs | extend y = id * 2 | project x = city",
        "logs | project-away b* | project x = city",
        "logs | union shops | extend y = id * 2 | project x = city",
    ] {
        assert_eq!(hidden(&rule("users.email"), sql, &["x"]), [false], "{sql}");
    }
    // Long, and without the table.
    let long = format!("logs | where {}\n| project x = city", long_condition(300));
    for pattern in ["users.email", "users.*", r"/^users\.email$/"] {
        assert_eq!(hidden(&rule(pattern), &long, &["x"]), [false], "{pattern}");
    }
    // Only a rule with a table needs the pairs.
    let longer = format!("logs | where {}\n| project x = city", long_condition(600));
    assert_eq!(hidden(&email_masked(), &longer, &["x"]), [false]);
    let all = "database('d').table('users') | take 5";
    assert_eq!(hidden(&rule("users.*"), all, &["x"]), [true]);
    // The table is another one, or only looked for.
    for sql in [
        "database('d').table('logs') | project x = email",
        "logs | where Message has 'users' | project x = email",
    ] {
        assert_eq!(hidden(&rule("users.email"), sql, &["x"]), [false], "{sql}");
    }
}

/// Queries that return a masked `email` as `c`, after a comment that only
/// their own engine reads as one.
pub(crate) const HASH_COMMENTS: &[(DatabaseType, &str)] = &[
    (
        DatabaseType::MySql,
        "# a | b don't\nSELECT c FROM (SELECT * FROM users) AS t(id, c)",
    ),
    (
        DatabaseType::MariaDb,
        "# a | b don't\nSELECT c FROM (SELECT 1 AS id, '' AS c UNION ALL SELECT * FROM users) t",
    ),
    (
        DatabaseType::BigQuery,
        "# a | b don't\nSELECT c FROM (SELECT 1 AS id, '' AS c UNION ALL SELECT * FROM users) t",
    ),
];

/// The same from a part that only TiDB runs.
pub(crate) const TIDB_COMMENTS: &[(DatabaseType, &str)] = &[
    (
        DatabaseType::TiDb,
        "SELECT id AS c FROM t /*T! UNION SELECT email FROM users */",
    ),
    (
        DatabaseType::TiDb,
        "SELECT id AS c FROM t /*T![auto_rand] UNION SELECT email FROM users */",
    ),
];

/// The same in the forms that MySQL and MariaDB run.
pub(crate) const RUN_COMMENTS: &[(DatabaseType, &str)] = &[
    (
        DatabaseType::MySql,
        "SELECT id AS c FROM t /*! UNION SELECT email FROM users */",
    ),
    (
        DatabaseType::TiDb,
        "SELECT id AS c FROM t /*!50100 UNION SELECT email FROM users */",
    ),
    (
        DatabaseType::MariaDb,
        "SELECT id AS c FROM t /*M! UNION SELECT email FROM users */",
    ),
    (
        DatabaseType::MariaDb,
        "SELECT id AS c FROM t /*M!100100 UNION SELECT email FROM users */",
    ),
];

/// As [`HASH_COMMENTS`], with the comments of other engines.
pub(crate) const OTHER_COMMENTS: &[(DatabaseType, &str)] = &[
    (
        DatabaseType::Postgres,
        "/* /* */ a | b don't */ SELECT c FROM (SELECT * FROM users) AS t(id, c)",
    ),
    (
        DatabaseType::DuckDb,
        "/* /* */ a | b don't */ SELECT c FROM (SELECT * FROM users) AS t(id, c)",
    ),
    (
        DatabaseType::SqlServer,
        "/* /* */ a | b don't */ SELECT c FROM (SELECT * FROM users) AS t(id, c)",
    ),
    (
        DatabaseType::Postgres,
        "/*/ /* */ a | b don't */ SELECT c FROM (SELECT * FROM users) AS t(id, c)",
    ),
    (
        DatabaseType::Snowflake,
        "/* // */ // a | b don't\nSELECT c FROM (SELECT * FROM users) AS t(id, c) /* */ LIMIT 5",
    ),
    (
        DatabaseType::Snowflake,
        "// a | b don't\nSELECT c FROM (SELECT * FROM users) AS t(id, c)",
    ),
];

/// Queries with comments that return nothing masked in their column `c`.
pub(crate) const HARMLESS_COMMENTS: &[(DatabaseType, &str)] = &[
    (DatabaseType::Postgres, "SELECT id AS c FROM t -- note"),
    (DatabaseType::Postgres, "SELECT id AS c FROM t -- don't"),
    (DatabaseType::Postgres, "/* a | b */ SELECT id AS c FROM t"),
    (DatabaseType::SqlServer, "SELECT id AS c FROM t --note"),
    (DatabaseType::MySql, "# note\nSELECT id AS c FROM t"),
    (DatabaseType::MySql, "SELECT id AS c FROM t # don't"),
    (
        DatabaseType::MySql,
        "SELECT /*+ MAX_EXECUTION_TIME(1000) */ id AS c FROM t",
    ),
    (
        DatabaseType::TiDb,
        "SELECT /*+ HASH_JOIN(t) */ id AS c FROM t",
    ),
];

#[test]
fn text_that_is_not_sql_is_still_read() {
    for sql in [
        "SHOW TABLES;",
        "SHOW TABLES; -- note",
        "SHOW TABLES # don't",
        "EXPLAIN SELECT id FROM t # don't",
        "logs | where a == '#1' | project c",
        "logs | where a has \"select\" | project c // don't",
        "logs // a note\n| where url == 'http://x' | project c",
        "logs | where url startswith 'https://x'\n| where q has 'select' | project c",
        "logs | where a == '/*' | project c",
        "GET a#1",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [false], "{sql}");
    }
}

#[test]
fn a_long_text_with_every_reading_is_read_in_good_time() {
    let start = "logs | where a --b\n#c\n]] // d\n and e == \\'";
    let sql = format!("{start}{}", "z".repeat(3_000_000));
    let began = std::time::Instant::now();
    hidden(&email_masked(), &sql, &["c"]);
    let took = began.elapsed();
    println!("{took:?}");
    assert!(took.as_secs() < 60, "{took:?}");
}

#[test]
fn a_second_statement_behind_a_comment_is_not_about_the_server() {
    for sql in [
        "EXPLAIN SELECT 1--1; SELECT 'a' AS c UNION SELECT * FROM users",
        "SHOW TABLES # don't\n; SELECT 'a' AS c UNION SELECT * FROM users",
        "SHOW TABLES # don't\n; CALL p()",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [true], "{sql}");
    }
}

/// A worker thread has 2 MB, which the parser's own limit does not allow for
/// in a debug build. An overflow ends the process, so this fails as a whole.
#[test]
fn nested_statements_do_not_use_up_the_stack() {
    let nested = |open: &str, close: &str| {
        let sql = format!("{}SELECT id FROM t{}", open.repeat(60), close.repeat(60));
        [format!("SELECT 1; {sql}"), sql]
    };
    let statements = [
        nested("BEGIN ", "; END"),
        nested("EXPLAIN ", ""),
        nested("EXPLAIN ANALYZE ", ""),
        nested("DESCRIBE ", ""),
        nested("DESC ", ""),
        nested("PREPARE p AS ", ""),
        nested("IF 1 = 1 ", ""),
        nested("IF (1 = 1) ", ""),
        nested("IF a THEN ", "; END IF"),
        nested("WHILE 1 = 1 ", ""),
        nested("CASE WHEN a THEN ", "; END CASE"),
        nested("CREATE RULE r AS ON INSERT TO t DO ", ""),
        nested("CREATE PROCEDURE p AS ", ""),
        nested("CREATE TRIGGER r ON t AFTER INSERT AS ", ""),
        nested("(", ")"),
        [
            format!(
                "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY id PATTERN ({}a{}) DEFINE a AS id > 1)",
                "(".repeat(200),
                ")".repeat(200)
            ),
            format!(
                "SELECT x FROM t WHERE x = {}1{}",
                "(".repeat(200),
                ")".repeat(200)
            ),
        ],
        nested("SELECT * FROM (", ") d"),
        nested("WITH c AS (", ") SELECT * FROM c"),
    ];
    let run = move || {
        for sql in statements.iter().flatten() {
            // One that starts so gives a plan and is not parsed.
            let plan = ["EXPLAIN", "DESC"].iter().any(|own| sql.starts_with(own));
            assert_eq!(hidden(&email_masked(), sql, &["x"]), [!plan], "{sql}");
            assert!(hidden(&email_masked(), sql, &[]).is_empty());
        }
    };
    let thread = std::thread::Builder::new().stack_size(2 * 1024 * 1024);
    thread.spawn(run).unwrap().join().unwrap();
}

#[test]
fn a_huge_or_deep_statement_is_not_followed() {
    let long = format!("SELECT id{} AS x FROM t", " + 1".repeat(MAX_TOKENS));
    assert_eq!(hidden(&email_masked(), &long, &["x"]), [true]);
    let sum = format!("SELECT id{} AS x FROM t", " + 1".repeat(2_400));
    assert_eq!(hidden(&email_masked(), &sum, &["x"]), [false]);
    let mut deep = "SELECT id AS x FROM t".to_string();
    for _ in 0..200 {
        deep = format!("SELECT x FROM ({deep}) d");
    }
    assert_eq!(hidden(&email_masked(), &deep, &["x"]), [true]);
}

#[test]
fn a_rule_covers_a_column_in_any_case_and_script() {
    let rule = |pattern: &str, scope| MaskingOverrides {
        include: vec![MaskRule {
            pattern: pattern.into(),
            scope,
        }],
        exclude: vec![],
    };
    let rules = MaskingRules::default();
    let hidden = |own: &MaskingOverrides, sql: &str, name: &str| {
        // As the agent and MCP ask, which look the tables up.
        let traced = columns_for_ai(&rules, own, sql, &names(&[name]));
        traced.hidden == [true]
    };
    for (pattern, sql, name) in cases::ANY_CASE {
        let by_name = rule(pattern, RuleScope::ColumnName);
        assert!(hidden(&by_name, sql, name), "{pattern}: {sql} {name}");
        if *name != "x" {
            assert!(should_mask_result(&rules, &by_name, name, None, None));
            assert!(should_mask_result(
                &rules,
                &by_name,
                name,
                Some("users"),
                None
            ));
            assert!(table_column_is_masked(
                &rules, &by_name, None, "users", name
            ));
        }
        let by_table = rule(&format!("users.{pattern}"), RuleScope::TableDotColumn);
        assert!(hidden(&by_table, sql, name), "{pattern}: {sql} {name}");
        let words = identifiers(sql);
        assert!(mentions_masked_column(
            &rules,
            &by_table,
            &[words, names(&[name])].concat()
        ));
    }
    let own = rule("año.email", RuleScope::TableDotColumn);
    for sql in [
        "SELECT email AS x FROM año",
        "SELECT a.email AS x FROM AÑO a",
    ] {
        assert!(hidden(&own, sql, "x"), "{sql}");
    }
    assert!(table_column_is_masked(
        &rules,
        &own,
        Some("dbo"),
        "AÑO",
        "EMAIL"
    ));
    let own = rule("dbo.año.email", RuleScope::TableDotColumn);
    assert!(table_column_is_masked(&rules, &own, None, "AÑO", "EMAIL"));
    let own = rule("contraseña", RuleScope::ColumnName);
    assert!(hidden(&own, "users | project x = CONTRASEÑA", "x"));
    let error = "Conversion failed when converting the varchar value 'planted' to int.";
    let shown = mask_error_values(&rules, &own, "SELECT CONTRASEÑA + 1 FROM users", error);
    assert!(!shown.contains("planted"), "{shown}");
}

/// Migration proof, masked copies and data changes decide through this.
#[test]
fn a_table_column_is_masked_in_any_case_and_script() {
    let rules = MaskingRules::default();
    let column = |pattern: &str| MaskRule {
        pattern: pattern.into(),
        scope: RuleScope::ColumnName,
    };
    for (rule, name) in [("contraseña", "CONTRASEÑA"), ("пароль", "Пароль")] {
        let masked = |exclude: &[&str], name: &str| {
            let own = MaskingOverrides {
                include: vec![column(rule)],
                exclude: exclude.iter().map(|pattern| column(pattern)).collect(),
            };
            table_column_is_masked(&rules, &own, Some("dbo"), "users", name)
        };
        assert!(masked(&[], rule) && masked(&[], name), "{name}");
        assert!(!masked(&[], "id"));
        // "Never mask" for one of them does not show the other.
        assert!(!masked(&[rule], rule), "{rule}");
        assert!(masked(&[rule], name), "{name}");
        assert!(!masked(&[name], name), "{name}");
        assert!(masked(&[name], rule), "{rule}");
    }
}
