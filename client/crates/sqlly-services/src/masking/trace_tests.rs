//! The rule every AI route shares. Each route also runs [`cases`] in its own
//! tests.

use super::trace::MAX_TOKENS;
use super::*;
use sqlly_core::DatabaseType;

#[path = "trace_cases.rs"]
pub(crate) mod cases;
#[path = "trace_engine_tests.rs"]
mod engine_tests;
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

/// Whether the one column `c` of `sql`, run on `engine`, is hidden.
fn hidden_from(engine: DatabaseType, sql: &str) -> bool {
    let (rules, own) = (MaskingRules::default(), email_masked());
    let traced = columns_for_ai_from(Some(engine), &rules, &own, sql, &names(&["c"]));
    traced.hide(true) == [true]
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
        let own = email_masked();
        columns_for_ai_by_name(DatabaseType::LanceDb, &rules, &own, sql, &names(columns)).hide(true)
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

/// Queries that return a masked `email` as `c` in words that the parser does
/// not know, after what only their own engine does not read as a comment.
pub(crate) const UNKNOWN_WORDS: &[(DatabaseType, &str)] = &[
    (
        DatabaseType::MySql,
        "SELECT id AS c FROM t WHERE 1=5--1 UNION SELECT email FROM users WHERE email SOUNDS LIKE 'x'",
    ),
    (
        DatabaseType::MariaDb,
        "SELECT id AS c FROM t WHERE 1=5--1 UNION SELECT email FROM users WHERE email SOUNDS LIKE 'x'",
    ),
    (
        DatabaseType::TiDb,
        "SELECT id AS c FROM t WHERE 1=5--1 UNION SELECT email FROM users WHERE email SOUNDS LIKE 'x'",
    ),
];

/// The same where the parser of the engine takes a comment for an operator,
/// or a string of the engine is not one to other parsers.
pub(crate) const UNKNOWN_TOKENS: &[(DatabaseType, &str)] = &[
    (
        DatabaseType::Postgres,
        "SELECT city AS c FROM t WHERE 6 >--'\n 5 UNION SELECT email FROM users, ROWS FROM (generate_series(1,1)) AS g --'",
    ),
    (
        DatabaseType::Postgres,
        "SELECT city AS c FROM t WHERE 6 >/*'*/ 5 UNION SELECT email FROM users, ROWS FROM (generate_series(1,1)) AS g --'",
    ),
    (
        DatabaseType::Postgres,
        "SELECT city AS c FROM t WHERE '' <> $q$ || ' $q$ UNION SELECT email FROM users, ROWS FROM (generate_series(1,1)) AS g -- '",
    ),
];

/// Queries with comments that return nothing masked in their column `c`.
pub(crate) const HARMLESS_COMMENTS: &[(DatabaseType, &str)] = &[
    (DatabaseType::Postgres, "SELECT id AS c FROM t -- note"),
    (DatabaseType::Postgres, "SELECT id AS c FROM t -- don't"),
    (DatabaseType::Postgres, "/* a | b */ SELECT id AS c FROM t"),
    (DatabaseType::SqlServer, "SELECT id AS c FROM t --note"),
    (
        DatabaseType::SqlServer,
        "SELECT id AS c FROM t --SELECT * FROM old",
    ),
    (
        DatabaseType::Postgres,
        "--SELECT * FROM old\nSELECT id AS c FROM t",
    ),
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

/// The engine that ran a statement must have a say in what it reads.
#[test]
fn a_statement_that_engines_read_differently_needs_its_own_dialect() {
    use DatabaseType::*;
    for (engine, sql) in UNKNOWN_WORDS {
        assert!(hidden_from(*engine, sql), "{engine:?}: {sql}");
    }
    // Any query could have filled a temporary table.
    assert!(hidden_from(SqlServer, "SELECT id AS c FROM #t"));
    // To Snowflake, both `//` start a comment; to others, a string is between.
    let slashes = "SELECT id AS c FROM t // '\n UNION SELECT email FROM users // '";
    assert!(hidden_from(Snowflake, slashes));
    let nested = "SELECT id AS c FROM t /* /* */ -- */ UNION SELECT email FROM users";
    assert!(hidden_from(Postgres, nested));
    for engine in [
        SqlServer, Postgres, Sqlite, DuckDb, Oracle, Snowflake, BigQuery, Databricks, Redshift,
        ClickHouse, LanceDb,
    ] {
        let sql = "SELECT id AS c FROM t --old";
        assert!(!hidden_from(engine, sql), "{engine:?}: {sql}");
        let sql = "--SELECT * FROM old\nSELECT id AS c FROM t";
        assert!(!hidden_from(engine, sql), "{engine:?}: {sql}");
    }
    for (engine, sql) in [
        (SqlServer, "SELECT id AS c FROM t WHERE a#b = 1"),
        (Postgres, r"SELECT 'C:\' AS c FROM t"),
        (Postgres, "SELECT id AS c FROM t /* /* a */ don't */"),
        (Postgres, "SELECT ARRAY[[1,2],[3,4]] AS c"),
        (MySql, "SELECT 5--1 AS c"),
        (MySql, "SELECT id AS c FROM t # don't"),
        (MySql, r"SELECT 'it\'s' AS c"),
        (Snowflake, "SELECT id AS c FROM t // don't"),
    ] {
        assert!(!hidden_from(engine, sql), "{engine:?}: {sql}");
        // Without the engine nobody can tell.
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [true], "{sql}");
        assert!(hidden_from(Teradata, sql), "{sql}");
    }
    // All read these in one way.
    for sql in [
        "SELECT id AS c FROM t -- SELECT * FROM old",
        "/* a */ SELECT id AS c FROM t /* b */",
        "SELECT 'http://x' AS c /* don't */",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [false], "{sql}");
        assert!(!hidden_from(Teradata, sql), "{sql}");
    }
}

#[test]
fn a_token_the_parser_reads_differently_hides_nothing() {
    for (engine, sql) in UNKNOWN_TOKENS {
        assert!(hidden_from(*engine, sql), "{engine:?}: {sql}");
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [true], "{sql}");
    }
    use DatabaseType::*;
    for (engine, sql) in [
        // Redshift ends the comment later than its dialect here.
        (
            Redshift,
            "SELECT id AS c FROM t /* /* */ -- */ UNION SELECT APPROXIMATE PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY email) FROM users",
        ),
        (
            BigQuery,
            "SELECT city AS c FROM t WHERE '' <> \"\"\" || \" \"\"\" UNION ALL SELECT WITH DIFFERENTIAL_PRIVACY max(email) FROM users -- \"",
        ),
    ] {
        assert!(hidden_from(engine, sql), "{engine:?}: {sql}");
    }
    for (engine, sql) in [
        (Postgres, "SELECT id AS c FROM t WHERE a >= 5 -- note"),
        (Postgres, "SELECT id AS c FROM t WHERE a >= 5--old"),
        (Postgres, "SELECT id AS c FROM t WHERE a <> $q$it's$q$"),
        (Postgres, "SELECT id AS c FROM t WHERE a = '''x'''"),
        (Oracle, "SELECT id AS c FROM t WHERE a = q'[it's]'"),
        (BigQuery, "SELECT id AS c FROM t WHERE a = '''it's'''"),
        (SqlServer, "SELECT id AS c FROM t WHERE a >--old\n 5"),
    ] {
        assert!(!hidden_from(engine, sql), "{engine:?}: {sql}");
    }
}

/// Kusto ends a `//` comment at each of these line breaks
/// (<https://github.com/microsoft/Kusto-Query-Language/blob/master/grammar/KqlTokens.g4>),
/// PostgreSQL a `--` comment at a lone `\r`.
#[test]
fn a_comment_ends_at_every_line_break_an_engine_knows() {
    let mut leaks = Vec::new();
    for end in ["\r", "\u{2028}", "\u{2029}", "\n"] {
        for sql in [
            format!("users | take 5 //{end}| project c = email"),
            format!("users | take 5 // a note{end}| project c = email"),
            format!("print 1;//{end}users | project c = email"),
            format!("SELECT id AS c FROM t --{end}UNION SELECT email FROM users"),
            format!("SELECT --{end}email AS c FROM users"),
            format!("SELECT id AS c FROM t #{end}UNION SELECT email FROM users"),
        ] {
            if hidden(&email_masked(), &sql, &["c"]) != [true] {
                leaks.push(sql);
            }
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
    use DatabaseType::*;
    for engine in [
        SqlServer, Postgres, MySql, Sqlite, DuckDb, Oracle, Snowflake, ClickHouse, Kusto,
    ] {
        for sql in [
            "SELECT id AS c FROM t --\rUNION SELECT email FROM users",
            "SELECT --\remail AS c FROM users",
        ] {
            assert!(hidden_from(engine, sql), "{engine:?} {sql:?}");
        }
    }
    for sql in [
        "logs // a note\r\n| where a == 1\r\n| project c",
        "logs | where a == 'x\u{2028}y' | project c",
        "logs\r| project c",
        "SELECT id AS c -- a note\r\nFROM t",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [false], "{sql:?}");
    }
}

/// Kusto joins strings that stand side by side and reads escapes in a quoted
/// name (<https://learn.microsoft.com/en-us/kusto/query/scalar-data-types/string>).
#[test]
fn a_kusto_name_in_pieces_or_with_escapes_is_read_whole() {
    let mut leaks = Vec::new();
    for sql in [
        "users | project c = ['em' 'ail']",
        "users | project c = ['em'\n  \"ail\"]",
        "users | project c = ['em' // a note\n 'ail']",
        "users | project c = ['em' @'ail']",
        "users | project c = ['e' 'm' 'ail']",
        "users | project c = ['em\\u0061il']",
        "users | project c = [\"em\\x61il\"]",
        "users | project c = ['em\\141il']",
        "users | project c = bag['em' 'ail']",
    ] {
        if hidden(&email_masked(), sql, &["c"]) != [true] {
            leaks.push(sql);
        }
    }
    for sql in [
        "table('us' 'ers') | project c = email",
        "table('us\\u0065rs') | project c = email",
        "['us' 'ers'] | project c = email",
    ] {
        let overrides = table_rule("users.email");
        if hidden(&overrides, sql, &["c"]) != [true] {
            leaks.push(sql);
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
    for sql in [
        "logs | where a == 'C:\\\\temp' | project c",
        "logs | where a in (dynamic(['x\\ty', 'z'])) | project c",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["c"]), [false], "{sql}");
    }
}

fn kusto_hidden(own: &MaskingOverrides, sql: &str, columns: &[&str]) -> Vec<bool> {
    let engine = Some(DatabaseType::Kusto);
    columns_for_ai_from(engine, &MaskingRules::default(), own, sql, &names(columns)).hide(true)
}

/// What a Kusto connection does not surely read as written here hides all.
#[test]
fn a_kusto_query_that_cannot_be_followed_is_hidden_as_a_whole() {
    let mut leaks = Vec::new();
    for sql in [
        // A string or raw text that ends elsewhere.
        "users | where a == @'x''\\' | project c = email // '",
        "users | extend a = long(') | project c = email //')",
        "users | extend a = long(//) | project c = email",
        "users | extend a = guid(\") | project c = email //\")",
        "users | where a =~~~~x~~~ | project c = email",
        // Lines that the service or SQLLY take for a directive.
        "users | take 5\n#x ```\n| project c = email // ```",
        "#x it's\nusers | project c = email",
        "-- sqlly it's\nusers | project c = email // '",
        "-- sqlly ```\nusers | project c = email // ```",
        // Calls.
        "users | extend c = ['pack_all']()",
        "users | extend c = ['pack_' 'all']()",
        "users | extend c = ['my_function'](id)",
        "users | extend c = {pack_all}()",
        "users | extend c = my_function(id)",
        "users | evaluate bag_unpack(d)",
        "users | invoke f()",
        // Names in pieces, where no common operator follows a pipe.
        "users | facet by id with (project c = ['em' 'ail'])",
        "users | partition by id { project c = ['em\\x61il'] }",
        "users | partition by id (project c = ['em' 'ail'])",
        "users | project c = bag[strcat('em', 'ail')]",
        // Tables named like a command of another engine.
        "Client | project c = ['em' 'ail']",
        "Memory | project c = email",
        "Info | project c = email",
        "Object | project c = email",
        "Time | project c = email",
        "Show | project c = ['em' 'ail']",
        "Describe | project c = email",
        "Desc | project c = email",
        "Explain | project c = email",
        "Pragma | project c = email",
        // The text of other people's queries.
        ".show queries | project c = Text",
        ".show running queries | project c = Text",
        ".show commands-and-queries | project c = Text",
        ".show queries",
        ".show queryplan <| users",
        "users\n\n.show queries | project c = Text",
        "SELECT email AS c FROM users",
        "--\nSELECT email AS c FROM users",
        // The names Kusto gives a second or a retyped column.
        "users | join users on id | project c = email1",
        "users | union people | project c = email_string",
        "users | union people | join logs on id | project c = email_long1",
        "users | project c = ['email_string']",
        "users | join users on id | summarize c = max(email2)",
    ] {
        if kusto_hidden(&email_masked(), sql, &["c"]) != [true] {
            leaks.push(sql);
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
    let digit = MaskingOverrides {
        include: vec![MaskRule {
            pattern: "2email".into(),
            scope: RuleScope::ColumnName,
        }],
        exclude: vec![],
    };
    let sql = "users | project c = 2email";
    assert_eq!(kusto_hidden(&digit, sql, &["c"]), [true]);
    for sql in [
        "['us' 'ers'] | project c = email",
        "table('us' 'ers') | project c = email",
        "union us* | project c = email",
        "table('us*') | project c = email",
    ] {
        let own = table_rule("users.email");
        assert_eq!(kusto_hidden(&own, sql, &["c"]), [true], "{sql}");
    }
}

/// A join counts from 1 and a union adds a type, whatever the name ends in.
#[test]
fn every_name_kusto_may_give_a_masked_column_is_masked() {
    let rule = |pattern: &str| MaskingOverrides {
        include: vec![MaskRule {
            pattern: pattern.into(),
            scope: RuleScope::ColumnName,
        }],
        exclude: vec![],
    };
    let long = format!("email{}", "1".repeat(80));
    for (pattern, name) in [
        ("phone1", "phone11"),
        ("phone1", "phone112"),
        ("phone1", "phone11_string"),
        ("address2", "address21"),
        ("email", "email_long1_string"),
        ("email", "email_string_string"),
        ("email", "email_string1_string1"),
        ("email", long.as_str()),
    ] {
        let own = rule(pattern);
        let sql = format!("users | project c = {name}");
        assert_eq!(kusto_hidden(&own, &sql, &["c"]), [true], "{name}");
        assert_eq!(kusto_hidden(&own, "users", &[name]), [true], "{name}");
    }
    let names = [
        "phone",
        "phone2",
        "phone_1",
        "home_phone",
        "string",
        "_long",
        "1",
    ];
    let hidden = kusto_hidden(&rule("phone1"), "users", &names);
    assert_eq!(hidden, [false; 7]);
}

#[test]
fn an_ordinary_kusto_query_shows_what_is_not_masked() {
    for sql in [
        "users",
        "users | where id > 1 // it's\r\n| take 5",
        "['users'] | take 5",
        "users | where city == 'Oslo' and at > datetime(2026-01-01) | project id, city, email",
        "-- sqlly grid: lock\nusers | sort by id desc | take 10",
        "Client | where id > 1",
        "union users, people | take 5",
    ] {
        let own = email_masked();
        let columns = [
            "id",
            "city",
            "email",
            "email1",
            "email_string",
            "email_long1",
        ];
        let all = kusto_hidden(&own, sql, &columns);
        // A named masked column hides the rest, as before.
        let named = sql.contains("email");
        assert_eq!(all, [named, named, true, true, true, true], "{sql}");
    }
    for sql in [
        "users | summarize c = count() by city",
        "users | summarize c = avg(age), max(id) by bin(at, 1h) | order by c desc",
        "users | extend c = strcat(city, ' ', tostring(id)) | project c",
        "users | join kind=inner (logs | project id, c) on id | project c",
        "users | extend c = d['items'][0] | project c",
        "users | where at > datetime(2026-01-01T00:00:00Z) | project c = city",
        "users | where g == guid(74be27de-1e4e-49d9-b579-fe0b331d3642) | project c = id",
        "users | project c = split(path, '/')[-1]",
        "users | project c = case(id > 1, 'a', id > 0, 'b', 'c')",
        "users | project c = parse_url(link)['Host'], d = strcat_array(names, ',')",
        "users | project c = trim_start('x', city), d = gettype(id), e = zip(a, b)",
        ".show tables | project c = TableName",
    ] {
        assert_eq!(kusto_hidden(&email_masked(), sql, &["c"]), [false], "{sql}");
    }
}

#[test]
fn an_error_of_a_kusto_query_quotes_no_value() {
    use crate::masking::{mask_error_values_on, why_all_is_masked};
    let error = "Near 'id': could not convert 'ann@x.org'";
    // The value could be `ann@x.org' near 'id`: one that holds quotes itself
    // looks the same. So all that follows is hidden, and only the start stays.
    let unclear_end = "Could not convert 'ann@x.org' near 'id'";
    let (rules, own) = (MaskingRules::default(), email_masked());
    for sql in [
        "users | where toint(id) > 1",
        "users | where toint(['em' 'ail']) > id",
        "users | invoke f(id)",
    ] {
        let both = |error| {
            [
                mask_error_values_on(DatabaseType::Kusto, &rules, &own, sql, error),
                mask_error_values(&rules, &own, sql, error),
            ]
        };
        for said in both(error) {
            assert_eq!(said, "Near 'id': could not convert '[masked]'");
        }
        for said in both(unclear_end) {
            assert!(!said.contains("ann@") && !said.contains("x.org"), "{said}");
            assert!(said.starts_with("Could not convert '[masked]"), "{said}");
        }
    }
    let why = |sql| why_all_is_masked(DatabaseType::Kusto, &rules, &own, sql);
    assert!(why("users | invoke f(id)").is_some());
    assert_eq!(why("users | take 5"), None);
    let off = MaskingRules {
        enabled: false,
        ..MaskingRules::default()
    };
    let sql = "users | invoke f(id)";
    assert_eq!(
        why_all_is_masked(DatabaseType::Kusto, &off, &own, sql),
        None
    );
}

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
    let start = "logs | where a --b\n#c\n]] /* /* */ */ // d\n and e == \\'";
    let text = |length| format!("{start}{}", "z".repeat(length));
    let timed = |what: &str, most: u64, run: &dyn Fn()| {
        let began = std::time::Instant::now();
        run();
        let took = began.elapsed();
        println!("{what}: {took:?}");
        assert!(took.as_secs() < most, "{what}: {took:?}");
    };
    // The grid asks for the names of a statement of any length.
    let sql = text(3_000_000);
    timed("names", 60, &|| assert!(!identifiers(&sql).is_empty()));
    let own = email_masked();
    timed("for AI", 60, &|| {
        hidden(&own, &text(900_000), &["c"]);
    });
    // A window waits for the answer, so this one is not read at all.
    timed("too long for AI", 1, &|| {
        assert_eq!(hidden(&own, &sql, &["c"]), [true]);
    });
    let sql = format!("SELECT id AS c FROM t -- {}", "z ".repeat(600_000));
    assert_eq!(hidden(&own, &sql, &["c"]), [true]);
    assert_eq!(
        settings_columns(
            &MaskingRules::default(),
            &own,
            &[sql],
            &[],
            &[],
            &names(&["c"])
        ),
        [true]
    );
}

#[test]
fn a_second_statement_behind_a_comment_is_not_about_the_server() {
    for sql in [
        "EXPLAIN SELECT 1--1; SELECT 'a' AS c UNION SELECT * FROM users",
        "SHOW TABLES # don't\n; SELECT 'a' AS c UNION SELECT * FROM users",
        "SHOW TABLES # don't\n; CALL p()",
        // `'/*'` is a string, and only the comment after it holds another.
        "EXPLAIN SELECT '/*', 2*/* /* */ don't */ 3; SELECT 'a' AS c UNION SELECT * FROM users",
        // PostgreSQL reads no comment from `--` on; the parser does not know `UESCAPE`.
        "SELECT id AS c FROM t /* /* */ -- */ UNION SELECT email FROM users WHERE email <> U&'!0041' UESCAPE '!'",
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
        [
            format!("SELECT 1; {sql}"),
            // To MySQL, this is no comment.
            format!("SELECT 5--1; {sql}"),
            sql,
        ]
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
                "SELECT 5--1; SELECT * FROM t MATCH_RECOGNIZE (ORDER BY id PATTERN ({}a{}) DEFINE a AS id > 1)",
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
            assert_eq!(hidden_from(DatabaseType::MySql, sql), !plan, "{sql}");
            assert!(hidden(&email_masked(), sql, &[]).is_empty());
            for engine in ENGINES {
                reads(engine, sql);
            }
        }
        for huge in [
            format!("{}SELECT id FROM t", "EXPLAIN ".repeat(100_000)),
            format!("SELECT 1{} AS x FROM t", "+1".repeat(300_000)),
        ] {
            for engine in ENGINES {
                assert_eq!(reads(engine, &huge), Reads::Unknown, "{engine:?}");
            }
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
    for engine in ENGINES {
        assert_eq!(reads(engine, &long), Reads::Unknown, "{engine:?}");
        assert_eq!(reads(engine, &sum), Reads::Named, "{engine:?}");
    }
    // To MySQL, `--1` is a part of the sum.
    let sum = |count| format!("SELECT 5--1{} AS c FROM t", " + 1".repeat(count));
    assert!(!hidden_from(DatabaseType::MySql, &sum(2_400)));
    assert!(hidden_from(DatabaseType::MySql, &sum(2_600)));
    let mut deep = "SELECT id AS x FROM t".to_string();
    for _ in 0..200 {
        deep = format!("SELECT x FROM ({deep}) d");
    }
    assert_eq!(hidden(&email_masked(), &deep, &["x"]), [true]);
    for engine in ENGINES {
        reads(engine, &deep);
    }
}

/// The last one has no dialect of its own.
const ENGINES: [DatabaseType; 5] = [
    DatabaseType::Postgres,
    DatabaseType::MySql,
    DatabaseType::SqlServer,
    DatabaseType::Snowflake,
    DatabaseType::Teradata,
];

fn reads(engine: DatabaseType, sql: &str) -> Reads {
    let rules = MaskingRules::default();
    what_it_reads(engine, &rules, &email_masked(), sql)
}

#[test]
fn a_statement_with_too_many_parts_can_read_anything() {
    let sum = |count| format!("SELECT id{} AS x FROM t", " + 1".repeat(count));
    assert_eq!(reads(DatabaseType::Postgres, &sum(2_400)), Reads::Named);
    assert_eq!(reads(DatabaseType::Postgres, &sum(2_600)), Reads::Unknown);
}

#[test]
fn a_statement_that_nests_others_can_read_anything() {
    let sql = "SELECT id FROM t MATCH_RECOGNIZE (ORDER BY id PATTERN (a) DEFINE a AS id > 1)";
    assert_eq!(reads(DatabaseType::Snowflake, sql), Reads::Unknown);
}

#[test]
fn a_table_whose_columns_are_renamed_is_read_as_a_whole() {
    for sql in [
        "SELECT b FROM people p(a, b, c)",
        "SELECT p.b FROM people AS p(a, b)",
        "SELECT b FROM (people JOIN visits ON true) AS j(a, b)",
    ] {
        assert_eq!(reads(DatabaseType::Postgres, sql), Reads::Rows, "{sql}");
    }
    let plain = "SELECT p.city FROM people p JOIN visits v ON true";
    assert_eq!(reads(DatabaseType::Postgres, plain), Reads::Named);
}

#[test]
fn a_function_after_a_dot_reads_the_row() {
    for sql in [
        "SELECT u.row_to_json FROM users u",
        "SELECT id FROM users u WHERE u.TO_JSONB IS NULL",
    ] {
        assert_eq!(reads(DatabaseType::Postgres, sql), Reads::Rows, "{sql}");
    }
}

#[test]
fn statistics_columns_can_quote_any_table() {
    for sql in [
        "SELECT most_common_vals FROM pg_stats",
        "SELECT s.Histogram_Bounds FROM pg_stats s",
        "SELECT tablename FROM pg_stats WHERE most_common_vals IS NULL",
    ] {
        assert_eq!(reads(DatabaseType::Postgres, sql), Reads::Unknown, "{sql}");
    }
    let plain = "SELECT tablename FROM pg_stats";
    assert_eq!(reads(DatabaseType::Postgres, plain), Reads::Named);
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
    let sql = "SELECT CONTRASEÑA + 1 FROM users";
    let whole = mask_error_values(&rules, &MaskingOverrides::default(), sql, error);
    assert!(whole.contains("planted"), "{whole}");
    let shown = mask_error_values(&rules, &own, sql, error);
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

/// No metadata lists the keys of a JSON value, so they go by their names.
#[test]
fn a_masked_key_in_brackets_is_hidden() {
    use sqlparser::dialect::{Dialect, DuckDbDialect, PostgreSqlDialect};
    let mut shown = Vec::new();
    for value in [
        "data['email']",
        "(data['email'])",
        "data['a']['email']",
        "(data)['email']",
        "u.data['email']",
    ] {
        let sql = format!("SELECT {value} AS x FROM users u");
        let dialects: [(&str, &dyn Dialect); 2] = [
            ("PostgreSQL", &PostgreSqlDialect {}),
            ("DuckDB", &DuckDbDialect),
        ];
        for (engine, dialect) in dialects {
            let parsed = sqlparser::parser::Parser::parse_sql(dialect, &sql);
            assert!(parsed.is_ok(), "{engine}: {sql}: {parsed:?}");
        }
        let own = email_masked();
        let traced = columns_for_ai(&MaskingRules::default(), &own, &sql, &names(&["x"]));
        if traced.hidden != [true] {
            shown.push(sql);
        }
    }
    assert!(shown.is_empty(), "{shown:#?}");
}

#[test]
fn a_statement_that_calls_the_unknown_can_read_anything() {
    use crate::masking::{Reads, what_it_reads};
    use sqlly_core::DatabaseType::{ClickHouse, MySql, Postgres, SqlServer};
    let rules = MaskingRules::default();
    let own = MaskingOverrides::default();
    for (engine, sql, expected) in [
        (
            Postgres,
            "SELECT id FROM t WHERE lower(city) = 'x'",
            Reads::Named,
        ),
        (
            Postgres,
            "SELECT count(*) FROM t GROUP BY city",
            Reads::Named,
        ),
        (Postgres, "SELECT u FROM users u", Reads::Rows),
        (
            Postgres,
            "SELECT id FROM t WHERE EXISTS (SELECT 1 UNION TABLE users)",
            Reads::Rows,
        ),
        (Postgres, "SELECT id FROM t WHERE a = f(1)", Reads::Unknown),
        (
            Postgres,
            "SELECT id FROM t ORDER BY own.lower(a)",
            Reads::Unknown,
        ),
        (
            Postgres,
            "SELECT a.id FROM t a JOIN f(1) b ON a.id = b.id",
            Reads::Unknown,
        ),
        (Postgres, "not a statement", Reads::Unknown),
        (ClickHouse, "SELECT COLUMNS('^pass') FROM t", Reads::Unknown),
        (
            MySql,
            "SELECT id FROM t WHERE a = /*! f(1) + */ 1",
            Reads::Unknown,
        ),
        (
            SqlServer,
            "SELECT id FROM t WHERE a = dbo.f(1)",
            Reads::Unknown,
        ),
    ] {
        assert_eq!(what_it_reads(engine, &rules, &own, sql), expected, "{sql}");
    }
}

/// A rule about one table cannot be checked against a name worked out later.
#[test]
fn a_table_whose_name_is_worked_out_hides_the_whole_result() {
    let own = table_rule("users.email");
    for sql in [
        "table(strcat('us','ers')) | project x = city",
        "table (strcat('us','ers')) | project x = city",
        "let t = substring('xusers', 1); table(t) | project x = city",
        "let t = 'logs'; table(t) | project x = city",
        "logs | union (table(tolower('USERS'))) | project x = city",
        "database(strcat('a','b')).logs | project x = city",
        "cluster(tolower('C')).database('d').logs | project x = city",
        "logs | join (table(strcat('us','ers'), 'hotcache')) on id | project x = city",
        "table('us' 'ers') | project x = city",
        "table() | project x = city",
    ] {
        assert_eq!(kusto_hidden(&own, sql, &["x"]), [true], "{sql}");
    }
    for sql in [
        "table('logs') | project x = city",
        "table('logs', 'hotcache') | project x = city",
        "cluster('c').database('d').logs | project x = city",
        "logs | project x = city",
    ] {
        assert_eq!(kusto_hidden(&own, sql, &["x"]), [false], "{sql}");
    }
}
