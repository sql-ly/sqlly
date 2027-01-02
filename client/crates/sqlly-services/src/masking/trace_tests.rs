//! The rule every AI route shares. Each route also runs [`cases`] in its own
//! tests.

use super::trace::MAX_TOKENS;
use super::*;
use crate::masking::mask_error_values_on;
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

/// As [`hidden`], for a query that ran on a semantic model.
fn model_hidden(own: &MaskingOverrides, sql: &str, columns: &[&str]) -> Vec<bool> {
    let engine = Some(DatabaseType::AnalysisServices);
    columns_for_ai_from(engine, &MaskingRules::default(), own, sql, &names(columns)).hide(true)
}

/// Whether the one column `c` of `sql`, run on `engine`, is hidden.
fn hidden_from(engine: DatabaseType, sql: &str) -> bool {
    let (rules, own) = (MaskingRules::default(), email_masked());
    let traced = columns_for_ai_from(Some(engine), &rules, &own, sql, &names(&["c"]));
    traced.hide(true) == [true]
}

/// Whether the one column `x` of `sql`, run on `engine`, is hidden.
fn x_hidden_from(engine: DatabaseType, sql: &str) -> bool {
    let (rules, own) = (MaskingRules::default(), email_masked());
    let traced = columns_for_ai_from(Some(engine), &rules, &own, sql, &names(&["x"]));
    traced.hide(true) == [true]
}

#[test]
fn a_renamed_masked_column_is_hidden() {
    for (sql, columns) in LEAKS {
        let hidden = hidden(&email_masked(), sql, columns);
        assert_eq!(hidden.last(), Some(&true), "{sql}: {hidden:?}");
    }
}

/// Queries that return a masked `Email` in their one column, `[x]`, with a
/// rule for the column and with one for the column of `Customer`.
const DAX_LEAKS: &[&str] = &[
    "EVALUATE SELECTCOLUMNS(Customer, \"x\", Customer[Email])",
    "EVALUATE SELECTCOLUMNS('Customer', \"x\", [Email])",
    "// c\nDEFINE VAR t = Customer EVALUATE SELECTCOLUMNS(t, \"x\", UPPER([Email]))",
    "DEFINE MEASURE Customer[m] = MAX(Customer[Email]) EVALUATE ROW(\"x\", [m])",
    "EVALUATE ROW(\"x\", CONCATENATEX(Customer, Customer[Email], \",\"))",
    "EVALUATE ROW(\"x\", TOCSV(Customer))",
    "EVALUATE ROW(\"x\", ToJson(TOPN(5, 'Customer')))",
    "EVALUATE UNION(ROW(\"x\", \"\"), Customer)",
    "EVALUATE TREATAS(Customer, Region[x])",
    "EVALUATE TREATAS(VALUES(Customer), Region[x])",
    "EVALUATE SELECTCOLUMNS(COLUMNSTATISTICS(), \"x\", [Max Value])",
    "EVALUATE DETAILROWS([Total])",
    "EVALUATE ROW(\"x\", TOPN(1, ALLEXCEPT(Customer, Customer[Id], Customer[City])))",
    "EVALUATE ROW(\"x\", CALCULATETABLE(ALLEXCEPT(Customer, Customer[Id])))",
    "EVALUATE UNION(ROW(\"x\", \"\"), TOPN(1, Customer))",
    "EVALUATE UNION(ROW(\"x\", \"\"), VALUES(Customer))",
    "EVALUATE UNION(ROW(\"x\", \"\"), VALUES(Customer[Email]))",
    "EVALUATE TREATAS(VALUES(Customer[Email]), Region[x])",
    "EVALUATE ROW(\"x\", My.Function(Customer))",
    "DEFINE FUNCTION f = (t : TABLE) => TOCSV(t) EVALUATE ROW(\"x\", f(Customer))",
    "EVALUATE ROW(\"x\", 1 | 2)",
    "EVALUATE ROW(\"x\", \"a",
    "EVALUATE Region; SELECT [Customer].[Email].Members ON 0 FROM [Sales]",
    "SELECT [Customer].[Email].Members ON 0 FROM [Sales]",
    "SELECT {[Measures].[m]} ON COLUMNS FROM [Sales]",
    "SELECT * FROM $SYSTEM.DISCOVER_SESSIONS",
    "SELECT [SESSION_ID] AS x FROM $SYSTEM.DISCOVER_SESSIONS",
    "SELECT [SESSION_ID] AS x FROM [$SYSTEM].[DISCOVER_SESSIONS]",
    "SELECT SESSION_ID AS x FROM [$System].DISCOVER_SESSIONS",
    "WITH MEMBER [Measures].[x] AS [Customer].[Email].CurrentMember.Name SELECT [Measures].[x] ON 0 FROM [Sales]",
];

#[test]
fn a_masked_column_renamed_in_dax_is_hidden() {
    for sql in DAX_LEAKS {
        for own in [
            email_masked(),
            table_rule("customer.email"),
            table_rule("customer.*"),
        ] {
            assert_eq!(model_hidden(&own, sql, &["[x]"]), [true], "{sql}");
            // On another engine it may be anything.
            assert_eq!(hidden(&own, sql, &["[x]"]), [true], "{sql}");
        }
    }
    let own = table_rule("Customer.Email");
    for (sql, columns) in [
        ("EVALUATE Customer", ["Customer[City]", "Customer[Email]"]),
        (
            "DEFINE TABLE t = Customer EVALUATE t",
            ["t[City]", "t[Email]"],
        ),
        (
            "EVALUATE SUMMARIZE(Customer, Customer[City], \"Email\", 1)",
            ["Customer[City]", "[Email]"],
        ),
    ] {
        assert_eq!(model_hidden(&own, sql, &columns), [false, true], "{sql}");
    }
}

#[test]
fn an_answer_in_dax_without_a_masked_column_is_not_hidden() {
    for sql in [
        "EVALUATE ROW(\"x\", COUNTROWS(Customer))",
        "EVALUATE SELECTCOLUMNS(Customer, \"x\", Customer[City])",
        "EVALUATE SUMMARIZECOLUMNS('Date'[Year], TREATAS({\"West\"}, Region[Name]), \"x\", [Total Sales])",
        "DEFINE MEASURE Sales[m] = VAR a = SUM(Sales[Amount]) RETURN DIVIDE(a, 2) EVALUATE ROW(\"x\", [m]) ORDER BY [x] DESC",
        "EVALUATE FILTER(Region, Region[Name] = \"email\" || Region[Name] IN {\"password\"}) -- email",
        "EVALUATE INFO.VIEW.TABLES()",
        "EVALUATE ROW(\"x\", CALCULATE([Total], ALLEXCEPT(Customer, Customer[City])))",
        "EVALUATE SUMMARIZECOLUMNS(TREATAS(VALUES(Region[Name]), Sales[Region]), \"x\", [Total])",
        "EVALUATE CALCULATETABLE(ROW(\"x\", [Total]), TREATAS(ALL('My Region'[Name], [Zone]), Sales[Region], Sales[Zone]))",
        "EVALUATE UNION(ROW(\"x\", [Total]), SELECTCOLUMNS(Customer, \"y\", Customer[City]), DISTINCT(Region[Name]))",
        "EVALUATE ROW(\"x\", USERPRINCIPALNAME())",
    ] {
        for own in [email_masked(), table_rule("Customer.Email")] {
            assert_eq!(model_hidden(&own, sql, &["[x]"]), [false], "{sql}");
        }
    }
    // An exemption for another table's column is none for this one.
    let mut own = email_masked();
    own.exclude.push(MaskRule {
        pattern: "Vendor.Email".into(),
        scope: RuleScope::TableDotColumn,
    });
    let columns = ["Vendor[Email]", "Customer[Email]"];
    let sql = "EVALUATE FILTER(Vendor, TRUE())";
    assert_eq!(model_hidden(&own, sql, &columns), [false, true]);
    // A mask on `*email*`, and one column that is exempt.
    let mut own = email_masked();
    own.exclude.push(MaskRule {
        pattern: "Vendor[Email]".into(),
        scope: RuleScope::ColumnName,
    });
    for (sql, column, masked) in [
        ("EVALUATE VALUES(Vendor[Email])", "Vendor[Email]", false),
        (
            "EVALUATE SELECTCOLUMNS('Vendor', \"x\", 'Vendor'[Email])",
            "[x]",
            false,
        ),
        (
            "EVALUATE SELECTCOLUMNS(Vendor, \"x\", [Email])",
            "[x]",
            true,
        ),
        (
            "EVALUATE ROW(\"x\", MAX(Vendor[Email]) & MAX(Customer[Email]))",
            "[x]",
            true,
        ),
        (
            "DEFINE TABLE Vendor = Customer EVALUATE SELECTCOLUMNS(Vendor, \"x\", Vendor[Email])",
            "[x]",
            true,
        ),
        (
            "DEFINE COLUMN Vendor[Email] = RELATED(t[c]) EVALUATE SELECTCOLUMNS(Vendor, \"x\", Vendor[Email])",
            "[x]",
            true,
        ),
    ] {
        assert_eq!(model_hidden(&own, sql, &[column]), [masked], "{sql}");
    }
    // Another table's column of that name.
    let sql = "EVALUATE SELECTCOLUMNS(Vendor, \"x\", Vendor[Email])";
    assert_eq!(
        model_hidden(&table_rule("Customer.Email"), sql, &["[x]"]),
        [false]
    );
}

#[test]
fn a_dax_name_can_be_written_in_other_ways() {
    let cyrillic = table_rule("Клиенты[Имя]");
    let sql = "EVALUATE SELECTCOLUMNS('Клиенты', \"x\", [ИМЯ])";
    assert_eq!(model_hidden(&cyrillic, sql, &["[x]"]), [true]);
    let sql = "EVALUATE SELECTCOLUMNS('Клиенты', \"x\", 'Клиенты'[ИМЯ])";
    assert_eq!(model_hidden(&cyrillic, sql, &["[x]"]), [true]);
    // An exemption is for the column as it is written.
    let own = MaskingOverrides {
        include: vec![MaskRule {
            pattern: "имя".into(),
            scope: RuleScope::ColumnName,
        }],
        exclude: cyrillic.include.clone(),
    };
    assert_eq!(model_hidden(&own, sql, &["[x]"]), [true]);
    let shown = sql.replace("ИМЯ", "Имя");
    assert_eq!(model_hidden(&own, &shown, &["[x]"]), [false]);
    // Some keywords can be the name of a table.
    let sql = "EVALUATE SELECTCOLUMNS(Start, \"x\", Start[Email])";
    assert_eq!(
        model_hidden(&table_rule("Start.Email"), sql, &["[x]"]),
        [true]
    );
    let level = MaskingOverrides {
        include: vec![MaskRule {
            pattern: "[Geography].[Geo].[City].[MEMBER_CAPTION]".into(),
            scope: RuleScope::ColumnName,
        }],
        exclude: vec![],
    };
    let sql = "EVALUATE SELECTCOLUMNS(Geography, \"x\", Geography[City])";
    assert_eq!(model_hidden(&level, sql, &["[x]"]), [true]);
}

/// `DEFINE` starts a line of an Oracle script, too.
#[test]
fn an_oracle_script_with_defines_does_not_lose_a_name() {
    for sql in [
        "DEFINE cutoff = 10\nSELECT \"EMAIL\" AS contact FROM users",
        "DEFINE table = users\nSELECT \"EMAIL\" AS contact FROM &table",
        "DEFINE table = 1\nSELECT \"EMAIL\" AS contact FROM users WHERE evaluate = 1",
        "DEFINE c = 1\nWITH t(a, b) AS (SELECT * FROM users) SELECT b FROM t",
        "DEFINE table = evaluate\nWITH t(a, b) AS (SELECT * FROM users) SELECT b FROM t",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["contact"]), [true], "{sql}");
    }
}

/// A column goes through only when every dialect that reads the statement
/// shows it, whichever comes first or last.
#[test]
fn all_dialects_have_to_agree() {
    for sql in [
        // To MySQL `--email` subtracts twice, to the others it is a comment.
        "SELECT 1 --email\n AS x FROM users",
        // To MySQL this is text, to the others a column.
        "SELECT \"email\" AS x FROM users",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["x"]), [true], "{sql}");
    }
    let sql = "SELECT 1 --city\n AS x FROM users";
    assert!(!x_hidden_from(DatabaseType::SqlServer, sql));
    assert!(!x_hidden_from(DatabaseType::MySql, sql));
}

/// A Redis command may quote one half of what a `table.column` rule names.
#[test]
fn names_and_quoted_text_count_together() {
    let rule = table_rule("users.email");
    for (sql, masked) in [
        ("HGET users 'email'", true),
        ("HGET 'users' email", true),
        ("HGET users 'city'", false),
        ("HGET shops 'email'", false),
    ] {
        assert_eq!(hidden(&rule, sql, &["x"]), [masked], "{sql}");
    }
}

/// Conditions inside expressions are no statements in one another, however
/// many there are.
#[test]
fn many_conditions_do_not_hide_a_column() {
    let distinct = ["count(DISTINCT IF(city = 'c', id, NULL))"; 12].join(" + ");
    let nested = format!(
        "{}'z'{}",
        "CASE WHEN id = 1 THEN 'a' ELSE ".repeat(12),
        " END".repeat(12)
    );
    for value in [distinct, nested] {
        let sql = format!("SELECT {value} AS x FROM users");
        assert_eq!(hidden(&email_masked(), &sql, &["x"]), [false], "{sql}");
    }
}

/// A refused or failed statement has no columns and is not looked into.
#[test]
fn a_result_without_columns_is_not_followed() {
    let rules = MaskingRules::default();
    let traced = columns_for_ai(&rules, &email_masked(), "SELECT * FROM t", &[]);
    assert_eq!(traced.tables, None);
    assert!(traced.hide(true).is_empty());
}

/// Quoted names with another case are other names to PostgreSQL and the same
/// to SQL Server.
#[test]
fn a_quoted_name_in_another_case_counts_as_both() {
    let own = email_masked();
    for sql in [
        "WITH \"Users\" AS (SELECT id AS email FROM t) SELECT email AS x FROM users",
        "WITH users AS (SELECT id AS email FROM t) SELECT email AS x FROM \"Users\"",
        "WITH \"C\" AS (SELECT id AS y FROM t), c AS (SELECT email AS y FROM users) SELECT y AS x FROM \"C\" UNION ALL SELECT y FROM c",
        "WITH c AS (SELECT email AS y FROM users), \"C\" AS (SELECT id AS y FROM t) SELECT y AS x FROM c",
    ] {
        assert_eq!(hidden(&own, sql, &["x"]), [true], "{sql}");
    }
    for sql in [
        "WITH C AS (SELECT id AS y FROM users) SELECT y AS x FROM c",
        "WITH \"C\" AS (SELECT id AS y FROM users) SELECT y AS x FROM \"C\"",
        // Neither the one nor a table of that name shows a masked column.
        "WITH [Cte] AS (SELECT id AS y FROM users) SELECT y AS x FROM cte",
        "WITH \"Cte\" AS (SELECT id AS y FROM users) SELECT y AS x FROM cte",
    ] {
        assert_eq!(hidden(&own, sql, &["x"]), [false], "{sql}");
    }
}

#[test]
fn a_kusto_name_can_be_written_in_other_ways() {
    let own = email_masked();
    for sql in [
        r"users | project x = ['em\u0061il']",
        r"users | project x = ['em\x61il']",
        "users | project x = [~~~email~~~]",
        "users | project x = bag[strcat('em', 'ail')]",
        "let k = strcat('em', 'ail'); users | project x = bag[k]",
        r"let k = 'em\u0061il'; users | project x = bag[k]",
        // Another engine may end this string elsewhere.
        r"users | where Message has 'a\u0061' | project x = city",
    ] {
        assert_eq!(hidden(&own, sql, &["x"]), [true], "{sql}");
    }
    let rule = table_rule("users.email");
    for sql in [
        "let t = strcat('us', 'ers'); table(t) | project x = email",
        r"table('us\u0065rs') | project x = email",
    ] {
        assert_eq!(hidden(&rule, sql, &["x"]), [true], "{sql}");
    }
    for sql in [
        "users | project x = strcat(city, 'a')",
        "users | project x = bag['city']",
        "database('d').table('users') | project x = strcat(city, 'a')",
    ] {
        assert_eq!(hidden(&own, sql, &["x"]), [false], "{sql}");
    }
    // Without the engine, every string counts once one of them names a table.
    let sql = "database('d').table('logs') | where Category == 'users' | project x = email";
    assert_eq!(hidden(&rule, sql, &["x"]), [true]);
    let sql = "database('d').table('logs') | where Category == 'email' | project x = city";
    assert_eq!(hidden(&own, sql, &["x"]), [true]);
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

#[test]
fn a_statement_is_what_any_engine_could_read_it_as() {
    for (sql, columns) in [
        // What follows is a string to an engine without `#` comments.
        (
            "# a | b don't\nSELECT x FROM (SELECT * FROM users) AS t(id, x)",
            &["x"][..],
        ),
        ("# a | b don't\nCALL p()", &["x"]),
        (
            "// a | b don't\nSELECT x FROM (SELECT * FROM users) AS t(id, x)",
            &["x"],
        ),
        (
            "EXPLAIN SELECT 1--1; SELECT 'a' AS a, 'b' AS b UNION SELECT * FROM users",
            &["a", "b"],
        ),
        (
            "SHOW TABLES # don't\n; SELECT 'a' AS a UNION SELECT * FROM users",
            &["a"],
        ),
        ("SHOW VARIABLES WHERE a | b # don't\n; CALL p()", &["x"]),
        // TiDB runs it.
        (
            "SELECT id AS x FROM t /*T! UNION SELECT email FROM users */",
            &["x"],
        ),
    ] {
        let hidden = hidden(&email_masked(), sql, columns);
        assert!(hidden.iter().all(|hidden| *hidden), "{sql}: {hidden:?}");
    }
    for sql in [
        "logs | where a == '#1' and b != 'it\\'s' | project x",
        "SHOW TABLES # don't",
        "SHOW TABLES --all",
        "EXPLAIN SELECT 5--1",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["x"]), [false], "{sql}");
    }
}

/// The engine that ran a statement must have a say in what it reads.
#[test]
fn a_text_that_only_one_engine_reads_so_needs_that_engine() {
    use DatabaseType::*;
    // MySQL's own parser does not know `SOUNDS LIKE`.
    let sounds = "SELECT id AS x FROM t WHERE 1=5--1 UNION SELECT email FROM users WHERE email SOUNDS LIKE 'x'";
    assert!(x_hidden_from(MySql, sounds));
    // To Snowflake, both `//` start a comment; to others, a string is between.
    let slashes = "SELECT id AS x FROM t // '\n UNION SELECT email FROM users // '";
    assert!(x_hidden_from(Snowflake, slashes));
    for (engine, sql) in [
        (SqlServer, "SELECT id AS x FROM t --SELECT * FROM old"),
        (Postgres, "--SELECT * FROM old\nSELECT id AS x FROM t"),
        (Postgres, r"SELECT 'C:\' AS x"),
        (Postgres, r"SELECT E'it\'s' AS x"),
        (Postgres, "SELECT $q$it's$q$ AS x"),
        (Postgres, "SELECT id AS x FROM t /* /* a */ don't */"),
        (Sqlite, "SELECT id AS x FROM t --old"),
        (Oracle, "SELECT id AS x FROM t --old"),
        (MySql, "SELECT 5--1 AS x"),
        (MySql, "SELECT id AS x FROM t # don't"),
        (MySql, r"SELECT 'it\'s' AS x"),
        (BigQuery, "SELECT '''it's''' AS x"),
        (Snowflake, "SELECT id AS x FROM t // don't"),
        (LanceDb, "SELECT id AS x FROM t --old"),
    ] {
        assert!(!x_hidden_from(engine, sql), "{engine:?}: {sql}");
        // Without the engine nobody can tell.
        assert_eq!(hidden(&email_masked(), sql, &["x"]), [true], "{sql}");
        assert!(x_hidden_from(Teradata, sql), "{sql}");
    }
    // All read these in one way.
    for sql in [
        "SELECT id AS x FROM t -- SELECT * FROM old",
        "SELECT 'http://x' AS x /* don't */",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["x"]), [false], "{sql}");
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
        "users | summarize arg_max(at, *) by id",
        "users | summarize c = count(), arg_min(bin(at, 1h), *) by id",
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
        "users | where notempty(city) and ingestion_time() > ago(1d) | project c = array_slice(tags, 0, 2)",
        ".show tables | project c = TableName",
    ] {
        assert_eq!(kusto_hidden(&email_masked(), sql, &["c"]), [false], "{sql}");
    }
}

#[test]
fn an_error_of_a_kusto_query_quotes_no_value() {
    use crate::masking::why_all_is_masked;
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
    assert_eq!(why("users | summarize arg_max(at, *) by id"), None);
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
            None,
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
        nested("CASE WHEN a THEN ", "; END CASE").map(|sql| format!("IF a THEN {sql}; END IF")),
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
            assert_eq!(x_hidden_from(DatabaseType::MySql, sql), !plan, "{sql}");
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
            Names::Other,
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

/// Some engines give the value of a key column under a name of their own.
#[test]
fn a_masked_key_is_hidden_under_its_second_name() {
    use DatabaseType::*;
    let rules = MaskingRules::default();
    let on = |engine, own: &MaskingOverrides, sql: &str| {
        let columns = names(&["x"]);
        match engine {
            Some(engine) => columns_for_ai_on(engine, &rules, own, sql, &columns),
            None => columns_for_ai(&rules, own, sql, &columns),
        }
    };
    let hidden =
        |engine, own: &MaskingOverrides, sql: &str| on(engine, own, sql).hide(true) == [true];
    let own = email_masked();
    for (engine, name) in [
        (Sqlite, "rowid"),
        (Sqlite, "ROWID"),
        (Sqlite, "_rowid_"),
        (Sqlite, "oid"),
        (MySql, "_rowid"),
        (SqlServer, "IDENTITYCOL"),
        (SqlServer, "ROWGUIDCOL"),
        (SqlServer, "$IDENTITY"),
        (SqlServer, "$ROWGUID"),
    ] {
        for sql in [
            format!("SELECT {name} AS x FROM users"),
            format!("SELECT u.{name} AS x FROM users u"),
            format!("SELECT max({name}) AS x FROM users"),
            format!("SELECT x FROM (SELECT {name} AS x FROM users) q"),
            format!("SELECT {name} AS x FROM (SELECT * FROM users) q"),
        ] {
            assert!(hidden(Some(engine), &own, &sql), "{engine:?}: {sql}");
            assert!(hidden(None, &own, &sql), "{sql}");
        }
    }
    // Which rows come back says nothing of the values in them.
    let sql = "SELECT city AS x FROM users WHERE rowid = 7";
    assert!(!hidden(Some(Sqlite), &own, sql));
    // A place or a version is not the value of a key.
    for (engine, name) in [
        (Oracle, "ROWID"),
        (Postgres, "ctid"),
        (Postgres, "oid"),
        (DuckDb, "rowid"),
        (SqlServer, "rowversion"),
    ] {
        let sql = format!("SELECT {name} AS x FROM users");
        assert!(!hidden(Some(engine), &own, &sql), "{engine:?}: {sql}");
    }
    assert!(!hidden(None, &own, "SELECT oid AS x FROM pg_class"));
    let sql = "SELECT rowid AS x FROM (SELECT id AS rowid FROM users) q";
    assert!(!hidden(Some(Sqlite), &own, sql));

    let sql = "SELECT rowid AS x FROM users";
    for (pattern, masked) in [
        ("users.ssn", true),
        ("main.users.ssn", true),
        ("users.*", true),
        ("us*.no", true),
        ("orders.email", false),
        ("main.orders.email", false),
    ] {
        let own = table_rule(pattern);
        assert_eq!(hidden(None, &own, sql), masked, "{pattern}");
        let only = MaskingRules {
            enabled: true,
            patterns: vec![],
        };
        let traced = columns_for_ai_on(Sqlite, &only, &own, sql, &names(&["x"]));
        assert_eq!(traced.hide(true), [masked], "{pattern}");
    }
    let mut exempt = own.clone();
    exempt.exclude.push(MaskRule {
        pattern: "rowid".into(),
        scope: RuleScope::ColumnName,
    });
    assert!(!hidden(Some(Sqlite), &exempt, sql));
    // The default rules count where the columns of the table are looked up.
    let none = MaskingOverrides::default();
    assert!(!hidden(None, &none, sql));
    let traced = on(Some(Sqlite), &none, sql);
    assert!(traced.tables.is_some());
    assert_eq!(traced.clone().hide(true), [true]);
    assert_eq!(traced.hide(false), [false]);
}

/// `ñ` and `n` with an accent of its own are one name to some engines.
#[test]
fn an_accent_that_is_a_character_of_its_own_hides_as_well() {
    let own = |pattern: &str, exclude: &[&str]| {
        let rule = |pattern: &str| MaskRule {
            pattern: pattern.into(),
            scope: RuleScope::ColumnName,
        };
        MaskingOverrides {
            include: vec![rule(pattern)],
            exclude: exclude.iter().map(|pattern| rule(pattern)).collect(),
        }
    };
    let forms = ["ñ", "n\u{303}"];
    for (one, other) in [(forms[0], forms[1]), (forms[1], forms[0])] {
        for sql in [
            format!("SELECT \"{other}\" AS x FROM users"),
            format!("SELECT u.{other} AS x FROM users u"),
            format!("users | project x = {other}"),
        ] {
            assert_eq!(hidden(&own(one, &[]), &sql, &["x"]), [true], "{sql}");
        }
        let sql = format!("EVALUATE SELECTCOLUMNS(Users, \"x\", Users[{other}])");
        assert_eq!(
            model_hidden(&own(one, &[]), &sql, &["[x]"]),
            [true],
            "{sql}"
        );
        let sql = format!("EVALUATE SELECTCOLUMNS(A{other}os, \"x\", [Email])");
        let rule = table_rule(&format!("A{one}os.Email"));
        assert_eq!(model_hidden(&rule, &sql, &["[x]"]), [true], "{sql}");
        // An exemption counts as it is written.
        let sql = format!("SELECT \"{other}\" AS x FROM users");
        assert_eq!(hidden(&own(one, &[one]), &sql, &["x"]), [true], "{sql}");
        assert_eq!(hidden(&own(one, &[other]), &sql, &["x"]), [false], "{sql}");
        // Names that a statement gives, written in the other form.
        for sql in [
            format!("WITH \"{one}\" AS (SELECT email AS x FROM users) SELECT x FROM \"{other}\""),
            format!(
                "WITH \"{one}\"(a, b) AS (SELECT id, email FROM users UNION ALL SELECT b, a FROM \"{other}\") SELECT a AS x FROM \"{one}\""
            ),
            format!("SELECT \"{other}\" AS x FROM (SELECT email AS \"{one}\", t.* FROM t) q"),
            format!("SELECT \"{other}\".c AS x FROM (SELECT email AS c FROM users) \"{one}\", t"),
        ] {
            assert_eq!(hidden(&email_masked(), &sql, &["x"]), [true], "{sql}");
        }
        for sql in [
            format!("WITH \"{one}\" AS (SELECT id AS x FROM users) SELECT x FROM \"{one}\""),
            format!("SELECT q.\"{one}\" AS x FROM (SELECT id AS \"{one}\" FROM users) q"),
        ] {
            assert_eq!(hidden(&email_masked(), &sql, &["x"]), [false], "{sql}");
        }
    }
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

#[test]
fn a_kusto_column_named_after_its_type_is_the_masked_one() {
    let sql = "union users, people | take 5";
    let names = ["id", "email_string", "email_long", "city_string"];
    let expected = [false, true, true, false];
    assert_eq!(hidden(&email_masked(), sql, &names), expected);
}

#[test]
fn a_kusto_table_by_itself_is_a_query() {
    let own = email_masked();
    for sql in ["users", "['users']", "let a = 1;\nusers", "show"] {
        let hidden = kusto_hidden(&own, sql, &["id", "email"]);
        assert_eq!(hidden, [false, true], "{sql}");
    }
    let sql = "['us' 'ers'] | take 5";
    let hidden = kusto_hidden(&table_rule("users.email"), sql, &["id", "email"]);
    assert_eq!(hidden, [true, true], "a name in pieces is not followed");
    for sql in [
        "OwnFunction()",
        "SELECT id FROM users",
        "--\nSELECT id FROM t",
    ] {
        assert_eq!(kusto_hidden(&own, sql, &["id"]), [true], "{sql}");
    }
}

/// A query without a common operator behind a pipe, and names that only the
/// service's own reading of them shows.
#[test]
fn every_kusto_query_is_read_by_its_own_rules() {
    for sql in [
        "users | facet by id with (project c = ['em' 'ail'])",
        "users | partition by id { project c = ['em' 'ail'] }",
        "show | project c = ['em' 'ail']",
        "users | extend a = long(//) | project c = email",
        "users | take 5\n#x ```\n| project c = email // ```",
        "users | extend c = ['my_function'](id)",
    ] {
        assert_eq!(kusto_hidden(&email_masked(), sql, &["c"]), [true], "{sql}");
    }
    let own = MaskingOverrides {
        include: vec![MaskRule {
            pattern: "2email".into(),
            scope: RuleScope::ColumnName,
        }],
        exclude: Vec::new(),
    };
    let sql = "users | project c = 2email";
    assert_eq!(kusto_hidden(&own, sql, &["c"]), [true]);
}

/// The text of a query can hold any value, a masked one too.
#[test]
fn the_text_of_other_queries_is_hidden() {
    for sql in [
        ".show queries | project x = Text",
        ".show running queries | project x = Text",
        ".show commands-and-queries | take 5",
        ".show queries",
    ] {
        assert_eq!(kusto_hidden(&email_masked(), sql, &["x"]), [true], "{sql}");
    }
    let sql = ".show tables | project TableName";
    assert_eq!(kusto_hidden(&email_masked(), sql, &["TableName"]), [false]);
}

#[test]
fn a_kusto_plan_is_not_a_result_that_can_be_followed() {
    for sql in [
        ".show queryplan <| users | take 5",
        ".show queryplan <| users",
    ] {
        assert_eq!(hidden(&email_masked(), sql, &["Plan"]), [true], "{sql}");
    }
}

/// Without a `project`, the result has all columns, as after `SELECT *`.
#[test]
fn a_kusto_query_reads_more_than_it_names() {
    let error = "Near 'id': could not convert 'ann@x.org'";
    let rules = MaskingRules::default();
    for engine in [DatabaseType::Kusto, DatabaseType::Postgres] {
        let sql = if engine == DatabaseType::Kusto {
            "users | where toint(id) > 1"
        } else {
            "SELECT * FROM users WHERE id > 1"
        };
        let said = mask_error_values_on(engine, &rules, &email_masked(), sql, error);
        assert_eq!(said, "Near 'id': could not convert '[masked]'");
    }
    assert_eq!(
        reads(DatabaseType::Kusto, "users | where id > 1"),
        Reads::Rows
    );
    for sql in [
        "users | invoke f()",
        "OwnFunction(1) | take 5",
        "union * | take 5",
    ] {
        assert_eq!(reads(DatabaseType::Kusto, sql), Reads::Unknown, "{sql}");
    }
    let off = MaskingRules {
        enabled: false,
        ..MaskingRules::default()
    };
    let sql = "users | take 5";
    let said = mask_error_values_on(DatabaseType::Kusto, &off, &email_masked(), sql, error);
    assert_eq!(said, error);
}

/// Whatever the connection's rules look like, Kusto gets no way around them.
#[test]
fn a_kusto_connection_hides_every_known_leak() {
    let all = cases::LEAKS.iter().chain(cases::KUSTO_LEAKS);
    // What is no KQL cannot run there.
    let all = all.filter(|(sql, _)| super::trace::may_be_kql(sql) && !sql.contains("HGET"));
    let mut seen = 0;
    for (sql, columns) in all {
        for own in [email_masked(), table_rule("users.email")] {
            let hidden = kusto_hidden(&own, sql, columns);
            assert_eq!(hidden.last(), Some(&true), "{sql}");
        }
        seen += 1;
    }
    assert!(seen > 25, "{seen}");
}

/// Without the engine, what only Kusto can run is still taken for that.
#[test]
fn a_kusto_leak_is_hidden_when_the_engine_is_not_known() {
    for (sql, columns) in cases::KUSTO_LEAKS {
        for own in [email_masked(), table_rule("users.email")] {
            let none = None;
            let hidden =
                columns_for_ai_from(none, &MaskingRules::default(), &own, sql, &names(columns));
            assert_eq!(hidden.hide(true).last(), Some(&true), "{sql}");
        }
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

#[test]
fn every_column_of_a_document_store_is_hidden() {
    use sqlly_core::DatabaseType::{Cassandra, MongoDb, Postgres};
    let (rules, own) = (MaskingRules::default(), email_masked());
    let columns = names(&["city", "email.work"]);
    // `x` could be any field.
    let sql = "db.users.aggregate([{$project: {city: '$email'}}])";
    for engine in [MongoDb, Cassandra] {
        for traced in [
            columns_for_ai_from(Some(engine), &rules, &own, sql, &columns),
            columns_for_ai_of(Some(engine), &rules, &own, sql, &columns),
        ] {
            assert_eq!(traced.named, [false, true], "{engine:?}");
            assert_eq!(traced.tables, None);
            assert_eq!(traced.hide(false), [true, true], "{engine:?}");
        }
        assert_eq!(what_it_reads(engine, &rules, &own, sql), Reads::Unknown);
    }
    // Without a rule there is nothing to hide.
    let none = MaskingRules {
        patterns: Vec::new(),
        ..rules.clone()
    };
    let open = columns_for_ai_of(Some(MongoDb), &none, &Default::default(), sql, &columns);
    assert_eq!(open.hide(true), [false, false]);
    // On an engine that speaks SQL, `email.id` is column `id` of a table.
    let sql = r#"SELECT city, id AS "email.id" FROM t"#;
    let columns = names(&["city", "email.id"]);
    let before = columns_for_ai(&rules, &own, sql, &columns);
    assert_eq!(before.hidden, [false, false]);
    let of = |engine| columns_for_ai_of(engine, &rules, &own, sql, &columns);
    assert_eq!(of(Some(Postgres)), before);
    assert_eq!(of(None).hidden, [false, true], "not known");
    assert_eq!(of(None).named, [false, true]);
}

#[test]
fn settings_go_by_the_engine_that_named_the_columns() {
    let rules = MaskingRules::default();
    let columns = names(&["email.id", "city"]);
    for (engine, hidden) in [
        (Some(DatabaseType::Postgres), [false, false]),
        (Some(DatabaseType::MongoDb), [true, false]),
        (None, [true, false]),
    ] {
        let found = settings_columns(engine, &rules, &email_masked(), &[], &[], &[], &columns);
        assert_eq!(found, hidden, "{engine:?}");
    }
}
