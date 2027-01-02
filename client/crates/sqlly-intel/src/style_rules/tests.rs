use sqlly_lang::sqlformat::SqlDialect;

use super::output::{FileResult, Issue, github, sarif, text};
use super::*;

fn all_on() -> RuleSet {
    let mut rules = RuleSet::default();
    for rule in Rule::ALL {
        rules.set_level(*rule, Some(Severity::Warning));
    }
    rules
}

fn run(sql: &str, dialect: SqlDialect, schema: Option<&LintSchema>) -> LintReport {
    lint(LintInput {
        text: sql,
        dialect,
        rules: &all_on(),
        schema,
    })
}

/// Whether `rule` is reported, and on which text.
fn hits(sql: &str, dialect: SqlDialect, rule: Rule) -> Vec<&str> {
    run(sql, dialect, None)
        .findings
        .iter()
        .filter(|f| f.rule == rule)
        .map(|f| &sql[f.start..f.end])
        .collect()
}

fn pg(sql: &str, rule: Rule) -> Vec<&str> {
    hits(sql, SqlDialect::Postgresql, rule)
}

fn schema() -> LintSchema {
    let mut schema = LintSchema::default();
    let made = schema.add_script(
        "CREATE TABLE orders (id INT, customer_id INT, total INT);\n\
         CREATE TABLE customers (id INT, name TEXT);",
        SqlDialect::Postgresql,
    );
    assert_eq!(made, 2);
    schema
}

#[test]
fn select_star_is_reported_only_where_it_reads_a_table() {
    assert_eq!(pg("SELECT * FROM t", Rule::SelectStar), ["*"]);
    assert_eq!(pg("SELECT a.* FROM t a", Rule::SelectStar), ["a.*"]);
    for fine in [
        "SELECT COUNT(*) FROM t",
        "SELECT 1 FROM t WHERE EXISTS (SELECT * FROM u)",
        "WITH q AS (SELECT id FROM t) SELECT * FROM q",
        "SELECT a * b AS c FROM t",
        "SELECT '*' AS star, \"*\" FROM t",
    ] {
        assert!(pg(fine, Rule::SelectStar).is_empty(), "{fine}");
    }
}

#[test]
fn comma_joins_are_told_from_function_calls_and_lateral() {
    assert_eq!(
        pg("SELECT 1 FROM a, b WHERE a.x = b.x", Rule::ImplicitJoin),
        [","]
    );
    for fine in [
        "SELECT x, y FROM a",
        "SELECT 1 FROM a, unnest(a.items) i",
        "SELECT 1 FROM a, LATERAL (SELECT 1) l",
        "SELECT 1 FROM a JOIN b ON f(a.x, b.x)",
    ] {
        assert!(pg(fine, Rule::ImplicitJoin).is_empty(), "{fine}");
    }
}

#[test]
fn joins_without_a_condition() {
    let rule = Rule::JoinWithoutCondition;
    assert_eq!(pg("SELECT 1 FROM a JOIN b", rule), ["JOIN"]);
    for fine in [
        "SELECT 1 FROM a CROSS JOIN b",
        "SELECT 1 FROM a NATURAL JOIN b",
        "SELECT 1 FROM a JOIN b USING (id)",
        "SELECT 1 FROM a JOIN b JOIN c ON b.x = c.x ON a.x = b.x",
        "SELECT 1 FROM a LEFT JOIN LATERAL (SELECT 1) q ON true",
    ] {
        assert!(pg(fine, rule).is_empty(), "{fine}");
    }
}

#[test]
fn an_array_joined_to_its_row_needs_no_condition() {
    let sql = "SELECT 1 FROM a LEFT JOIN UNNEST(a.items) AS item";
    let rule = Rule::JoinWithoutCondition;
    assert!(hits(sql, SqlDialect::Bigquery, rule).is_empty());
    assert_eq!(pg(sql, rule), ["JOIN"]);
}

#[test]
fn update_and_delete_need_a_where() {
    let rule = Rule::MissingWhere;
    assert_eq!(pg("UPDATE t SET a = 1", rule).len(), 1);
    assert_eq!(pg("DELETE FROM t; SELECT 1 WHERE true", rule).len(), 1);
    for fine in [
        "UPDATE t SET a = CASE WHEN b THEN 1 ELSE 2 END WHERE id = 1",
        "DELETE FROM t WHERE id = 1",
        "INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1",
        "SELECT a FROM t FOR UPDATE",
        "CREATE TABLE c (a INT REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL)",
        "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1 WHEN NOT MATCHED THEN INSERT VALUES (1)",
        "GRANT SELECT, DELETE ON t TO r",
    ] {
        assert!(pg(fine, rule).is_empty(), "{fine}");
    }
}

#[test]
fn comparisons_that_are_never_true() {
    assert_eq!(
        pg("SELECT 1 FROM t WHERE a = NULL", Rule::NullComparison),
        ["= NULL"]
    );
    assert!(
        pg(
            "UPDATE t SET a = NULL WHERE b IS NULL",
            Rule::NullComparison
        )
        .is_empty()
    );
    let oracle = "SELECT 1 FROM t WHERE a = ''";
    assert_eq!(
        hits(oracle, SqlDialect::Oracle, Rule::EmptyStringIsNull),
        ["= ''"]
    );
    assert!(pg(oracle, Rule::EmptyStringIsNull).is_empty());
}

#[test]
fn dialect_rules_run_only_on_their_database() {
    let pipes = "SELECT a || b AS c FROM t";
    assert_eq!(hits(pipes, SqlDialect::Mysql, Rule::PipeIsOr), ["||"]);
    // These read with MySQL's tokens but concatenate with `||`.
    for other in [
        SqlDialect::Bigquery,
        SqlDialect::Databricks,
        SqlDialect::ClickHouse,
        SqlDialect::Postgresql,
    ] {
        assert!(hits(pipes, other, Rule::PipeIsOr).is_empty(), "{other:?}");
    }
    let hint = "SELECT a FROM t WITH (NOLOCK)";
    assert_eq!(hits(hint, SqlDialect::Tsql, Rule::NolockHint), ["NOLOCK"]);
}

#[test]
fn naming_checks_the_names_being_given() {
    let style = StyleFile::parse(
        "rules:\n  naming:\n    tables: snake_case\n    columns: snake_case\n    aliases: snake_case\n    banned-prefixes: [tbl_]\n",
    )
    .unwrap();
    let sql = "CREATE TABLE tbl_Orders (Id INT, total NUMERIC(10, 2), PRIMARY KEY (Id));\nSELECT o.Id AS OrderId FROM Orders o";
    let report = lint(LintInput {
        text: sql,
        dialect: SqlDialect::Postgresql,
        rules: style.rules(),
        schema: None,
    });
    let named: Vec<&str> = report
        .findings
        .iter()
        .filter(|f| f.rule == Rule::Naming)
        .map(|f| f.detail.as_str())
        .collect();
    assert_eq!(
        named,
        [
            "tbl_Orders: snake_case",
            "Id: snake_case",
            "OrderId: snake_case"
        ],
        "one entry a place; the prefix is on the same name"
    );
}

#[test]
fn schema_rules_say_when_they_did_not_run() {
    let sql = "SELECT nme FROM customers";
    let without = run(sql, SqlDialect::Postgresql, None);
    assert_eq!(
        without.skipped,
        [
            Rule::UnknownTable,
            Rule::UnknownColumn,
            Rule::AmbiguousColumn
        ]
    );
    let schema = schema();
    let with = run(sql, SqlDialect::Postgresql, Some(&schema));
    assert!(with.skipped.is_empty());
    assert!(
        with.findings
            .iter()
            .any(|f| f.rule == Rule::UnknownColumn && f.detail == "nme")
    );
}

#[test]
fn schema_rules_find_wrong_names_and_accept_right_ones() {
    let schema = schema();
    let of = |sql: &str| -> Vec<(Rule, String)> {
        run(sql, SqlDialect::Postgresql, Some(&schema))
            .findings
            .into_iter()
            .filter(|f| f.rule.needs_schema())
            .map(|f| (f.rule, f.detail))
            .collect()
    };
    assert_eq!(
        of("SELECT o.id FROM orderz o"),
        [(Rule::UnknownTable, "orderz".to_string())]
    );
    assert_eq!(
        of("SELECT o.totl FROM orders o"),
        [(Rule::UnknownColumn, "o.totl".to_string())]
    );
    assert_eq!(
        of("SELECT id FROM orders o JOIN customers c ON c.id = o.customer_id"),
        [(Rule::AmbiguousColumn, "id: o, c".to_string())]
    );
    for fine in [
        "WITH recent AS (SELECT id FROM orders) SELECT id, whatever FROM recent",
        "CREATE TEMP TABLE scratch (a INT); SELECT a FROM scratch",
        "SELECT table_name FROM information_schema.tables",
        "SELECT total AS amount FROM orders ORDER BY amount",
        "SELECT SUM(total) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS s FROM orders",
        "SELECT CAST(total AS INT) AS t, CURRENT_DATE AS d FROM orders",
        "SELECT name FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id AND name = 'x')",
    ] {
        assert!(of(fine).is_empty(), "{fine}");
    }
}

#[test]
fn an_empty_schema_is_not_a_schema() {
    assert!(LintSchema::from_snapshot(&sqlly_lang::sqlmodel::ModelSnapshot::empty()).is_none());
    assert!(LintSchema::default().is_empty());
}

#[test]
fn safe_fixes_change_only_spelling() {
    let input = "select count(*) total, a.x from a join b on a.x != b.x where a.y = null";
    let rules = all_on();
    let fixed = fix(LintInput {
        text: input,
        dialect: SqlDialect::Postgresql,
        rules: &rules,
        schema: None,
    });
    assert_eq!(
        fixed.text,
        "select count(*) as total, a.x from a inner join b on a.x <> b.x where a.y = null"
    );
    assert_eq!(fixed.count, 3);
    // The NULL comparison changes results, so it stays a suggestion.
    let report = run(&fixed.text, SqlDialect::Postgresql, None);
    let null = report
        .findings
        .iter()
        .find(|f| f.rule == Rule::NullComparison)
        .unwrap();
    assert!(!null.fix.as_ref().unwrap().safe);
}

#[test]
fn aliases_are_not_guessed() {
    for (sql, dialect) in [
        (
            "SELECT PRIOR name FROM t CONNECT BY PRIOR id = p",
            SqlDialect::Oracle,
        ),
        ("SELECT a::int FROM t", SqlDialect::Postgresql),
        ("SELECT x AT TIME ZONE tz FROM t", SqlDialect::Postgresql),
        ("SELECT BINARY name FROM t", SqlDialect::Mysql),
    ] {
        assert!(hits(sql, dialect, Rule::ColumnAliasAs).is_empty(), "{sql}");
    }
}

#[test]
fn not_equal_before_a_minus_keeps_its_meaning() {
    let mut rules = all_on();
    rules.not_equal = NotEqual::Bang;
    let fixed = fix(LintInput {
        text: "SELECT a FROM t WHERE a <>-1",
        dialect: SqlDialect::Postgresql,
        rules: &rules,
        schema: None,
    });
    assert_eq!(fixed.text, "SELECT a FROM t WHERE a != -1");
}

#[test]
fn broken_sql_is_reported_and_never_fixed() {
    let sql = "SELECT a b FROM t WHERE x = 'never closed";
    let report = run(sql, SqlDialect::Postgresql, None);
    assert!(
        report
            .not_checked
            .iter()
            .any(|n| n.reason == NotCheckedReason::Unreadable)
    );
    let rules = all_on();
    let fixed = fix(LintInput {
        text: sql,
        dialect: SqlDialect::Postgresql,
        rules: &rules,
        schema: None,
    });
    assert_eq!((fixed.text.as_str(), fixed.count), (sql, 0));
}

#[test]
fn templates_are_read_where_they_can_be() {
    let report = run(
        "{{ config(materialized='table') }}\nSELECT * FROM {{ ref('orders') }}",
        SqlDialect::Postgresql,
        None,
    );
    assert!(report.not_checked.is_empty(), "{:?}", report.not_checked);
    assert!(report.findings.iter().any(|f| f.rule == Rule::SelectStar));

    let report = run(
        "SELECT a FROM t {% if x %} JOIN u {% endif %} WHERE {{ my_filter() }}",
        SqlDialect::Postgresql,
        None,
    );
    let reasons: Vec<_> = report.not_checked.iter().map(|n| n.reason).collect();
    assert_eq!(
        reasons,
        [
            NotCheckedReason::TemplateBranches,
            NotCheckedReason::TemplateExpression
        ]
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.rule == Rule::JoinWithoutCondition)
    );
}

#[test]
fn comments_switch_named_rules_off() {
    let stars = |sql: &str| pg(sql, Rule::SelectStar).len();
    assert_eq!(stars("SELECT * FROM t -- lint:ignore select-star"), 0);
    assert_eq!(
        stars("-- lint:ignore select-star: export\r\nSELECT * FROM t"),
        0
    );
    assert_eq!(stars("SELECT * FROM t -- lint:ignore implicit-join"), 1);
    assert_eq!(
        stars("-- lint:off select-star\nSELECT * FROM t;\n-- lint:on select-star\nSELECT * FROM t"),
        1
    );
    assert_eq!(
        stars("-- lint:ignore-file select-star\nSELECT * FROM t;\nSELECT * FROM t"),
        0
    );
    // One that names nothing is itself reported, and hides nothing.
    let sql = "SELECT * FROM t -- lint:ignore";
    assert_eq!(stars(sql), 1);
    assert_eq!(pg(sql, Rule::Suppression).len(), 1);
    assert_eq!(
        pg("SELECT 1 -- lint:ignore selct-star", Rule::Suppression).len(),
        1
    );
}

#[test]
fn hostile_text_does_not_panic() {
    for sql in [
        "",
        ")",
        "(((",
        "SELECT",
        "SELECT ,",
        "FROM",
        "WITH",
        "WITH a AS",
        "SELECT * FROM",
        "UPDATE",
        "DELETE FROM",
        "CREATE TABLE",
        "CREATE TABLE (",
        "SELECT a FROM t ORDER BY",
        "SELECT TOP",
        "JOIN JOIN",
        "SELECT a.",
        "SELECT .a FROM .",
        "é SELECT * FROM ü, ß",
        "{{",
        "{% if %}",
        "SELECT * FROM t LIMIT",
        "-- lint:",
        "/* lint:ignore */",
    ] {
        for dialect in SqlDialect::all() {
            run(sql, *dialect, Some(&schema()));
        }
    }
}

#[test]
fn the_starter_file_means_the_defaults() {
    for dialect in SqlDialect::all() {
        let style = StyleFile::parse(&starter(*dialect)).unwrap();
        assert_eq!(style.rules(), &RuleSet::default());
        assert_eq!(style.format_on_save, Some(false));
    }
}

#[test]
fn style_file_mistakes_name_the_line() {
    let line = |text: &str| StyleFile::parse(text).unwrap_err().line;
    assert_eq!(line("version: 1\nrules:\n  selct-star: error\n"), Some(3));
    assert_eq!(line("rules:\n  select-star: loud\n"), Some(2));
    assert_eq!(
        line("rules:\n  select-star: off\n  select-star: off\n"),
        Some(3)
    );
    assert_eq!(line("format:\n  indentWidth: wide\n"), Some(2));
    assert_eq!(line("format:\n  formatOnPaste: true\n"), Some(2));
    assert_eq!(line("a: &x 1\nb: *x\n"), Some(2));
    assert!(StyleFile::parse("a: [").is_err());
    assert_eq!(StyleFile::parse("").unwrap(), StyleFile::default());
}

#[test]
fn overrides_apply_to_their_files() {
    let style = StyleFile::parse(
        "dialect: tsql\nformat:\n  indentWidth: 2\nrules:\n  select-star: error\nexclude: [vendor/]\noverrides:\n  - files: [\"legacy/**/*.sql\"]\n    dialect: oracle\n    rules:\n      select-star: off\n",
    )
    .unwrap();
    let legacy = style.for_path("legacy/a/b.sql");
    assert_eq!(legacy.rules.level(Rule::SelectStar), None);
    assert_eq!(legacy.dialect, SqlDialect::Oracle);
    assert_eq!(legacy.format.unwrap().dialect, SqlDialect::Oracle);
    let other = style.for_path("models/b.sql");
    assert_eq!(other.rules.level(Rule::SelectStar), Some(Severity::Error));
    assert!(style.excludes("db/vendor/x.sql"));
    assert!(!style.excludes("db/vendored.sql"));
}

#[test]
fn globs() {
    for (pattern, path, wanted) in [
        ("*.sql", "a/b/c.sql", true),
        ("a/*.sql", "a/b/c.sql", false),
        ("a/**/c.sql", "a/c.sql", true),
        ("a/**", "a/b/c.sql", true),
        ("target", "x/target/y.sql", true),
        ("a?c.sql", "abc.sql", true),
        ("*a*b*.sql", "xaxxb.sql", true),
        ("", "a.sql", false),
    ] {
        assert_eq!(glob_match(pattern, path), wanted, "{pattern} {path}");
    }
}

#[test]
fn changing_one_level_keeps_the_rest_of_the_file() {
    let text =
        "# ours\nrules:\n  select-star: error # agreed in May\n  naming:\n    tables: snake_case\n";
    assert_eq!(
        set_rule_level(text, Rule::SelectStar, None).unwrap(),
        "# ours\nrules:\n  select-star: off # agreed in May\n  naming:\n    tables: snake_case\n"
    );
    assert_eq!(
        set_rule_level(text, Rule::Naming, Some(Severity::Error)).unwrap(),
        "# ours\nrules:\n  select-star: error # agreed in May\n  naming:\n    severity: error\n    tables: snake_case\n"
    );
    let added = set_rule_level("version: 1\r\n", Rule::JoinType, Some(Severity::Info)).unwrap();
    assert_eq!(added, "version: 1\r\nrules:\r\n  join-type: info\r\n");
    // A layout the line edit does not understand is refused, not mangled.
    assert_eq!(
        set_rule_level("rules: {select-star: off}\n", Rule::Naming, None),
        None
    );
}

#[test]
fn formatting_is_compared_with_the_file_as_it_is() {
    let style = StyleFile::parse("format: {}\n").unwrap();
    let prefs = style.for_path("a.sql").format.unwrap();
    let FormatCheck::Differs(out) = check_format("select a,b from t\n", &prefs) else {
        panic!("expected a new layout");
    };
    assert!(out.ends_with('\n'));
    assert_eq!(check_format(&out, &prefs), FormatCheck::Same);
    assert_eq!(check_format("", &prefs), FormatCheck::Same);
    assert!(matches!(
        check_format("select 'x", &prefs),
        FormatCheck::Declined(_)
    ));
    assert_eq!(
        check_format("-- lint:ignore-file format\nselect a,b from t", &prefs),
        FormatCheck::Ignored
    );
}

#[test]
fn sqlfluff_settings_carry_over_and_the_rest_is_named() {
    let import = sqlfluff::import(
        "[sqlfluff]\ndialect = snowflake\nmax_line_length = 100\nexclude_rules = AM04,\n    RF05\nrunaway_limit = 10\n\n[sqlfluff:layout:type:comma]\nline_position = leading\n\n[sqlfluff:rules:capitalisation.keywords]\ncapitalisation_policy = lower\n\n[sqlfluff:rules:convention.not_equal]\npreferred_not_equal_style = c_style\n\n[flake8]\nmax = 1\n",
    )
    .unwrap();
    let style = StyleFile::parse(&import.style).unwrap().for_path("a.sql");
    assert_eq!(style.dialect, SqlDialect::Snowflake);
    assert_eq!(style.rules.level(Rule::SelectStar), None);
    assert_eq!(style.rules.level(Rule::NotEqual), Some(Severity::Error));
    assert_eq!(style.rules.not_equal, NotEqual::Bang);
    assert_eq!(style.format.unwrap().max_line_length(), 100);
    assert!(import.style.contains("commaStyle: leading"));
    assert!(import.style.contains("keywordCase: lowercase"));
    let left: Vec<&str> = import.left_out.iter().map(|l| l.setting.as_str()).collect();
    assert_eq!(left, ["runaway_limit = 10"]);
    assert!(sqlfluff::import("[flake8]\nx = 1\n").is_none());

    let toml = sqlfluff::import(
        "[tool.sqlfluff.core]\ndialect = \"bigquery\"\n[tool.sqlfluff.rules.\"capitalisation.keywords\"]\ncapitalisation_policy = \"upper\"\n",
    )
    .unwrap();
    assert!(toml.style.contains("dialect: bigquery"));
    assert!(toml.style.contains("keywordCase: uppercase"));
    assert!(toml.left_out.is_empty());
}

#[test]
fn output_escapes_what_it_is_given() {
    let mut file = FileResult::new("a b/c,d:e.sql".into());
    file.issues.push(Issue {
        rule: Rule::Naming,
        severity: Severity::Error,
        line: 2,
        column: 3,
        end_line: 2,
        end_column: 5,
        message: "100%\n::error::x\u{1b}[31m".into(),
        fix: None,
    });
    let files = [file];
    assert_eq!(
        github(&files),
        "::error file=a b/c%2Cd%3Ae.sql,line=2,endLine=2,col=3,endColumn=5,title=naming::100%25%0A::error::x\u{1b}[31m\n"
    );
    assert!(!text(&files).contains('\u{1b}'));
    let sarif = sarif(&files, "1.0");
    let result = &sarif["runs"][0]["results"][0];
    assert_eq!(
        result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "a%20b/c%2Cd%3Ae.sql"
    );
    let index = result["ruleIndex"].as_u64().unwrap() as usize;
    assert_eq!(
        sarif["runs"][0]["tool"]["driver"]["rules"][index]["id"],
        result["ruleId"]
    );
}

#[test]
fn a_style_file_reaches_down_but_not_out_of_the_repository() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let deep = repo.join("models/staging");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir(repo.join(".git")).unwrap();
    std::fs::write(dir.path().join(FILE_NAME), "version: 1\n").unwrap();
    let sql = deep.join("a.sql");
    assert_eq!(discover::find(&sql), None);
    let own = repo.join(FILE_NAMES[1]);
    std::fs::write(&own, "version: 1\n").unwrap();
    assert_eq!(discover::find(&sql), Some(own.clone()));
    assert_eq!(discover::relative(&own, &sql), "models/staging/a.sql");
    assert!(discover::load(&repo.join("missing.yml")).is_err());
}

/// What `--fix` makes of a script.
fn fixed(sql: &str, dialect: SqlDialect) -> String {
    fix(LintInput {
        text: sql,
        dialect,
        rules: &all_on(),
        schema: None,
    })
    .text
}

#[test]
fn fixes_leave_what_only_looks_like_a_mistake() {
    for (sql, dialect) in [
        (
            "SELECT x.a FROM t x LEFT DIRECTED JOIN u y ON x.a = y.a",
            SqlDialect::Snowflake,
        ),
        (
            "SELECT a.x FROM a {{ var('kind') }} JOIN b ON a.x = b.x",
            SqlDialect::Postgresql,
        ),
        // One-word statements need no semicolon before them.
        ("SELECT a\nBREAK", SqlDialect::Tsql),
        ("SELECT f(a)\nCONTINUE", SqlDialect::Tsql),
        ("SELECT f(a)\nCHECKPOINT", SqlDialect::Tsql),
    ] {
        assert_eq!(fixed(sql, dialect), sql);
    }
}

#[test]
fn an_equals_sign_names_a_column_only_in_t_sql() {
    let sql = "SELECT a, total = b FROM t";
    let rule = Rule::ExpressionAlias;
    assert_eq!(pg(sql, rule), ["total = b"]);
    assert!(hits(sql, SqlDialect::Tsql, rule).is_empty());
}

#[test]
fn grouping_that_databases_accept_is_not_reported() {
    let rule = Rule::UngroupedColumn;
    assert_eq!(pg("SELECT a, COUNT(*) AS n FROM t", rule), ["a"]);
    // The offsets are those of the script, not of the query.
    assert_eq!(
        hits(
            "SELECT 1 AS one\nGO\nSELECT b, COUNT(*) AS n FROM t\nGO",
            SqlDialect::Tsql,
            rule
        ),
        ["b"]
    );
    for (sql, dialect) in [
        (
            "SELECT a, COUNT(*) AS n FROM t GROUP BY 1",
            SqlDialect::Postgresql,
        ),
        (
            "SELECT a, COUNT(*) AS n FROM t GROUP BY ALL",
            SqlDialect::Snowflake,
        ),
        // The key decides the rest of its row.
        (
            "SELECT c.id, c.name, COUNT(*) AS n FROM customers c GROUP BY c.id",
            SqlDialect::Postgresql,
        ),
        ("SELECT a, MAX(b) AS top FROM t", SqlDialect::Sqlite),
        (
            "SELECT CURRENT_USER, COUNT(*) AS n FROM t",
            SqlDialect::Postgresql,
        ),
    ] {
        assert!(hits(sql, dialect, rule).is_empty(), "{sql}");
    }
}

#[test]
fn a_query_that_picks_the_rows_is_a_condition() {
    let rule = Rule::MissingWhere;
    for sql in [
        "WITH d AS (SELECT id FROM t WHERE n > 1) DELETE FROM d",
        "WITH d AS (SELECT a FROM t WHERE n > 1) UPDATE d SET a = 1",
        "UPDATE x SET a = 1 FROM (SELECT a FROM t WHERE n > 1) x",
    ] {
        assert!(hits(sql, SqlDialect::Tsql, rule).is_empty(), "{sql}");
    }
    let other = "WITH d AS (SELECT id FROM t) DELETE FROM u";
    assert_eq!(hits(other, SqlDialect::Tsql, rule).len(), 1);
}

#[test]
fn columns_that_are_not_mistakes() {
    let schema = schema();
    let wrong = |sql: &str, dialect: SqlDialect| -> Vec<Rule> {
        run(sql, dialect, Some(&schema))
            .findings
            .iter()
            .map(|f| f.rule)
            .filter(|r| r.needs_schema())
            .collect()
    };
    let pg = SqlDialect::Postgresql;
    assert_eq!(wrong("SELECT nope FROM orders", pg), [Rule::UnknownColumn]);
    assert_eq!(
        wrong(
            "SELECT id FROM orders o JOIN customers c ON o.id = c.id",
            pg
        ),
        [Rule::AmbiguousColumn]
    );
    for (sql, dialect) in [
        (
            "SELECT customer_id, COUNT(*) AS made FROM orders GROUP BY customer_id HAVING made > 1",
            SqlDialect::Mysql,
        ),
        ("SELECT id + total amount FROM orders ORDER BY amount", pg),
        (
            "SELECT o.id FROM orders o JOIN customers c ON c.id = o.customer_id ORDER BY id",
            pg,
        ),
        (
            "SELECT id AS k FROM orders UNION ALL SELECT id FROM customers ORDER BY k",
            pg,
        ),
        ("SELECT to_jsonb(o) AS doc FROM orders o", pg),
        (
            "SELECT DATEADD(days, 1, CURRENT_DATE) AS d FROM orders",
            SqlDialect::Snowflake,
        ),
        (
            "SELECT c.name, x.k FROM customers c CROSS JOIN LATERAL (SELECT o.id AS k FROM orders o WHERE name = 'x') x",
            pg,
        ),
    ] {
        assert!(wrong(sql, dialect).is_empty(), "{sql}");
    }
}

#[test]
fn a_table_of_another_database_is_not_called_missing() {
    let mut schema = LintSchema::default();
    schema.add_script("CREATE TABLE shop.orders (id INT);", SqlDialect::Postgresql);
    let missing = |sql: &str, dialect: SqlDialect| {
        run(sql, dialect, Some(&schema))
            .findings
            .iter()
            .filter(|f| f.rule == Rule::UnknownTable)
            .count()
    };
    assert_eq!(
        missing("SELECT id FROM shop.orderz", SqlDialect::Postgresql),
        1
    );
    assert_eq!(missing("SELECT id FROM crm.people", SqlDialect::Mysql), 0);
    assert_eq!(
        missing("SELECT id FROM `shop.orders`", SqlDialect::Bigquery),
        0
    );
    assert_eq!(
        missing("SELECT id FROM `acme.crm.people`", SqlDialect::Bigquery),
        0
    );
}

#[test]
fn schema_scripts_that_change_a_table_leave_its_columns_open() {
    let mut schema = LintSchema::default();
    let made = schema.add_script(
        "CREATE TABLE orders (id INT);\n\
         ALTER TABLE orders ADD COLUMN total INT;\n\
         CREATE TABLE plain (id INT);\n\
         ALTER TABLE plain ADD CONSTRAINT pk PRIMARY KEY (id);\n\
         CREATE TRANSIENT TABLE staged (id INT);",
        SqlDialect::Snowflake,
    );
    assert_eq!(made, 3);
    let wrong = |sql: &str| {
        run(sql, SqlDialect::Snowflake, Some(&schema))
            .findings
            .iter()
            .filter(|f| f.rule.needs_schema())
            .count()
    };
    assert_eq!(wrong("SELECT total FROM orders"), 0);
    assert_eq!(wrong("SELECT anything FROM staged"), 0);
    // `total` itself is a SQLite function, which is never reported.
    assert_eq!(wrong("SELECT nope FROM plain"), 1);
}

#[test]
fn only_a_table_made_like_another_leaves_its_columns_open() {
    let mut schema = LintSchema::default();
    schema.add_script(
        "CREATE TABLE codes (id INT, code TEXT, CHECK (code LIKE 'a%'));\n\
         CREATE TABLE copies (extra INT, LIKE codes);",
        SqlDialect::Postgresql,
    );
    let wrong = |sql: &str| {
        run(sql, SqlDialect::Postgresql, Some(&schema))
            .findings
            .iter()
            .filter(|f| f.rule == Rule::UnknownColumn)
            .count()
    };
    assert_eq!(wrong("SELECT nope FROM codes"), 1);
    assert_eq!(wrong("SELECT code FROM copies"), 0);
}

#[test]
fn a_routine_body_is_listed_as_not_checked() {
    let report = run(
        "DO LANGUAGE plpgsql $$\nBEGIN\n  DELETE FROM t;\nEND\n$$;",
        SqlDialect::Postgresql,
        None,
    );
    assert_eq!(report.not_checked.len(), 1);
    assert_eq!(report.not_checked[0].reason, NotCheckedReason::RoutineBody);
}

#[test]
fn a_comment_before_code_covers_only_its_own_line() {
    let sql = "/* lint:ignore select-star */ SELECT * FROM t;\nSELECT * FROM t";
    assert_eq!(pg(sql, Rule::SelectStar).len(), 1);
}

#[test]
fn columns_on_one_long_line_are_counted_from_its_start() {
    let text = "é, é, é\nab";
    let lines = Lines::new(text);
    assert_eq!(lines.line_column(4), (1, 4));
    assert_eq!(lines.line_column(8), (1, 7));
    // Going back, and on to the next line.
    assert_eq!(lines.line_column(4), (1, 4));
    assert_eq!(lines.line_column(text.len()), (2, 3));
}

#[test]
fn a_huge_style_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    std::fs::write(&path, "# x\n".repeat(200_000)).unwrap();
    assert_eq!(
        discover::load(&path).unwrap_err().problem,
        StyleProblem::TooLarge
    );
}

#[test]
fn a_comment_still_covers_its_statement_after_formatting() {
    let style = StyleFile::parse("dialect: postgresql\nformat: {}\n").unwrap();
    let prefs = style.for_path("a.sql").format.unwrap();
    for sql in [
        "SELECT * FROM a; -- lint:ignore select-star: an export\nSELECT b FROM c;\n",
        "SELECT b FROM c;\n-- lint:ignore select-star: an export\nSELECT * FROM a;\n",
    ] {
        assert!(pg(sql, Rule::SelectStar).is_empty(), "{sql}");
        let FormatCheck::Differs(out) = check_format(sql, &prefs) else {
            panic!("expected a new layout");
        };
        assert!(out.contains("SELECT\n"), "{out}");
        assert!(pg(&out, Rule::SelectStar).is_empty(), "{out}");
    }
}

#[test]
fn a_comment_covers_one_statement_or_query_and_only_the_named_rule() {
    let left = |sql: &str, dialect| hits(sql, dialect, Rule::SelectStar).len();
    for (sql, wanted) in [
        // The statements around it stay checked.
        (
            "SELECT\n*\nFROM a;\nSELECT\n*\nFROM b; -- lint:ignore select-star\nSELECT\n*\nFROM c;",
            2,
        ),
        // Two on the line: both, as the line is covered too.
        (
            "SELECT * FROM a; SELECT * FROM b; -- lint:ignore select-star",
            0,
        ),
        (
            "/* lint:ignore select-star */ SELECT\n*\nFROM a;\nSELECT * FROM b",
            1,
        ),
        ("SELECT\n*\nFROM a -- lint:ignore naming", 1),
        // One query of a WITH list, not the whole model.
        (
            "WITH a AS (\nSELECT\n*\nFROM {{ ref('x') }}\n), -- lint:ignore select-star\nb AS (\nSELECT\n*\nFROM y\n)\nSELECT a.id FROM a JOIN b ON a.id = b.id",
            1,
        ),
        (
            "WITH a AS (\nSELECT\n*\nFROM x -- lint:ignore select-star\n)\nSELECT\n*\nFROM y",
            1,
        ),
        (
            "WITH a AS (SELECT 1 AS n),\n-- lint:ignore select-star\nb AS (\nSELECT\n*\nFROM y\n)\nSELECT\n*\nFROM z",
            1,
        ),
        // In the middle of a statement: the next line.
        ("SELECT\n*\n-- lint:ignore select-star\nFROM a", 1),
        // The query of an INSERT belongs to it.
        (
            "-- lint:ignore select-star\nINSERT INTO t\nSELECT\n*\nFROM a;\nSELECT * FROM b",
            1,
        ),
    ] {
        assert_eq!(left(sql, SqlDialect::Postgresql), wanted, "{sql}");
    }
    // No semicolons to tell the statements apart.
    for (sql, wanted) in [
        (
            "SELECT\n*\nFROM a\nSELECT\n*\nFROM b -- lint:ignore select-star\nSELECT\n*\nFROM c",
            2,
        ),
        (
            "-- lint:ignore select-star\nSELECT\n*\nFROM a\nGO\nSELECT\n*\nFROM b",
            1,
        ),
    ] {
        assert_eq!(left(sql, SqlDialect::Tsql), wanted, "{sql}");
    }
}

#[test]
fn a_comment_on_a_statement_does_not_leave_the_file_unformatted() {
    let style = StyleFile::parse("format: {}\n").unwrap();
    let prefs = style.for_path("a.sql").format.unwrap();
    for sql in [
        "-- lint:ignore format\nselect a,b from t",
        "select a,b from t -- lint:ignore format",
    ] {
        assert_ne!(check_format(sql, &prefs), FormatCheck::Ignored, "{sql}");
    }
}

#[test]
fn a_word_on_its_own_line_is_no_alias_in_tsql() {
    let rules = all_on();
    let input = |text| LintInput {
        text,
        dialect: SqlDialect::Tsql,
        rules: &rules,
        schema: None,
    };
    for sql in [
        "SELECT SUSER_NAME()\nREVERT",
        "SELECT SUSER_NAME() REVERT",
        "SELECT name\nSHUTDOWN",
        "SELECT dbo.f()\nnext_word",
    ] {
        assert_eq!(fix(input(sql)).text, sql);
    }
    assert_eq!(fix(input("SELECT a b FROM t")).text, "SELECT a AS b FROM t");
    assert_eq!(
        fix(input("SELECT a\n[b] FROM t")).text,
        "SELECT a\nAS [b] FROM t"
    );
    assert_eq!(
        hits(
            "SELECT a\nb FROM t",
            SqlDialect::Postgresql,
            Rule::ColumnAliasAs
        ),
        ["b"]
    );
}

#[test]
fn a_change_with_template_branches_is_listed_as_not_checked() {
    for (sql, wanted) in [
        ("DELETE FROM t {% if x %} WHERE id = 1 {% endif %}", 1),
        ("UPDATE t SET a = 1 {% if x %} WHERE id = 1 {% endif %};", 1),
        // Listed once, with the query in it.
        (
            "DELETE FROM t WHERE id IN (SELECT id FROM u {% if x %} WHERE a = 1 {% endif %})",
            1,
        ),
        // The whole statement stands in the branch.
        ("{% if x %} DELETE FROM t WHERE id = 1 {% endif %}", 0),
        (
            "DELETE FROM t WHERE id = 1; {% if x %} UPDATE t SET a = 1 WHERE id = 2 {% endif %}",
            0,
        ),
    ] {
        let report = run(sql, SqlDialect::Postgresql, None);
        assert_eq!(report.not_checked.len(), wanted, "{sql}");
        assert!(
            report
                .not_checked
                .iter()
                .all(|n| n.reason == NotCheckedReason::TemplateBranches)
        );
    }
}

#[test]
fn a_set_option_does_not_join_two_statements() {
    let sql = "SELECT\n*\nFROM a\nSET NOCOUNT ON\nSELECT\n*\nFROM b -- lint:ignore select-star";
    assert_eq!(hits(sql, SqlDialect::Tsql, Rule::SelectStar).len(), 1);
}

#[test]
fn tsql_variables_leave_the_column_rules_on() {
    let schema = schema();
    let unknown = |sql: &str, dialect| {
        run(sql, dialect, Some(&schema))
            .findings
            .iter()
            .filter(|f| f.rule == Rule::UnknownColumn)
            .map(|f| sql[f.start..f.end].to_string())
            .collect::<Vec<_>>()
    };
    let sql = "DECLARE @d INT = 1;\nSELECT nope FROM orders WHERE id = @d";
    assert_eq!(unknown(sql, SqlDialect::Tsql), ["nope"]);
    let sql = "CREATE FUNCTION f() RETURNS INT AS BEGIN SELECT nope FROM orders; END";
    assert!(unknown(sql, SqlDialect::Mysql).is_empty());
    let sql = "DECLARE @d INT;\nSELECT a, b + 1 FROM t";
    assert_eq!(
        hits(sql, SqlDialect::Tsql, Rule::ExpressionAlias),
        ["b + 1"]
    );
}

#[test]
fn a_routine_body_in_plain_quotes_is_listed_too() {
    let bodies = |sql: &str, dialect| {
        run(sql, dialect, None)
            .not_checked
            .iter()
            .filter(|n| n.reason == NotCheckedReason::RoutineBody)
            .count()
    };
    for (sql, wanted) in [
        ("DO LANGUAGE plpgsql $$ BEGIN DELETE FROM t; END $$;", 1),
        (
            "SELECT 1;\nCREATE OR REPLACE FUNCTION f() RETURNS INT AS 'SELECT 1' LANGUAGE sql",
            1,
        ),
        // The name of a library, not code.
        (
            "CREATE FUNCTION f() RETURNS INT AS 'MODULE_PATHNAME' LANGUAGE c",
            0,
        ),
        ("SELECT 'a b' AS c", 0),
    ] {
        assert_eq!(bodies(sql, SqlDialect::Postgresql), wanted, "{sql}");
    }
    let alias = "CREATE PROCEDURE p AS SELECT a AS 'my name' FROM t";
    assert_eq!(bodies(alias, SqlDialect::Tsql), 0);
}

#[test]
fn a_comment_that_cannot_apply_to_the_layout_is_reported() {
    for (sql, wanted) in [
        ("SELECT 1 -- lint:ignore format", 1),
        ("-- lint:off format\nSELECT 1", 1),
        ("-- lint:ignore-file format\nSELECT 1", 0),
    ] {
        assert_eq!(pg(sql, Rule::Suppression).len(), wanted, "{sql}");
    }
}
