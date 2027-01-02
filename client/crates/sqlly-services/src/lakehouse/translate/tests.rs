use super::*;

const ALL: [Target; 5] = [
    Target::Snowflake,
    Target::BigQuery,
    Target::Databricks,
    Target::Redshift,
    Target::ClickHouse,
];

fn relations() -> Vec<Relation> {
    vec![
        Relation {
            name: "orders".into(),
            origin: Origin::Pulled {
                sql: "SELECT id, total FROM shop.orders -- all\n;".into(),
                limited: true,
                masked: true,
            },
        },
        Relation {
            name: "clicks".into(),
            origin: Origin::Files("`my-proj`.web.clicks".into()),
        },
        Relation {
            name: "raw".into(),
            origin: Origin::Files(String::new()),
        },
        Relation {
            name: "other".into(),
            origin: Origin::Elsewhere("Prod PG".into()),
        },
    ]
}

fn run(sql: &str, target: Target) -> Translation {
    translate(sql, target, &relations()).unwrap()
}

/// The statement on one line, when nothing was left untranslated.
fn clean(sql: &str, target: Target) -> String {
    let done = run(sql, target);
    assert_eq!(done.untranslated, [], "{sql} for {target:?}");
    done.sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn left(sql: &str, target: Target) -> Vec<String> {
    run(sql, target)
        .untranslated
        .into_iter()
        .map(|item| item.construct)
        .collect()
}

fn keys(sql: &str, target: Target) -> Vec<&'static str> {
    run(sql, target)
        .review
        .iter()
        .filter_map(|message| message.key())
        .collect()
}

#[test]
fn an_extract_becomes_its_own_query_and_files_their_table() {
    let sql = "SELECT orders.id, count(*) FROM orders JOIN clicks c ON c.id = orders.id GROUP BY 1";
    let done = run(sql, Target::BigQuery);
    assert_eq!(done.untranslated, []);
    assert!(
        done.sql
            .starts_with("WITH lake_orders AS (\nSELECT id, total FROM shop.orders -- all\n)")
    );
    assert!(
        done.sql
            .contains("FROM lake_orders AS orders\nINNER JOIN `my-proj`.web.clicks AS c ON")
    );
    let review = keys(sql, Target::BigQuery);
    assert!(review.contains(&"workbench.lakehouse.review_limited"));
    assert!(review.contains(&"workbench.lakehouse.review_masked"));
}

#[test]
fn every_piece_without_a_form_is_named() {
    for (sql, expected) in [
        (
            "SELECT list_transform(a, x -> x + 1) FROM clicks",
            "list_transform",
        ),
        (
            "SELECT * FROM read_parquet('s3://b/x.parquet')",
            "read_parquet",
        ),
        ("SELECT * FROM 's3://b/x.parquet'", "s3://b/x.parquet"),
        ("SELECT * FROM raw", "raw"),
        ("SELECT * FROM other", "other"),
        ("SELECT * FROM nowhere", "nowhere"),
        ("SELECT DISTINCT ON (a) a, b FROM clicks", "ON"),
        ("SELECT [1, 2] FROM clicks", "[1, 2]"),
        ("SELECT a::INTEGER[] FROM clicks", "INTEGER[]"),
        ("SELECT strftime(a, '%Y') FROM clicks", "strftime"),
    ] {
        for target in ALL {
            let done = run(sql, target);
            assert!(
                done.untranslated
                    .iter()
                    .any(|item| item.construct.contains(expected)),
                "{sql} for {target:?}: {:?}",
                done.untranslated
            );
            assert!(done.sql.starts_with("-- Not translated"));
        }
    }
}

#[test]
fn a_construct_cannot_leave_its_comment() {
    let done = run(
        "SELECT strftime(a, 'x\n; DROP TABLE t; --') FROM clicks",
        Target::Snowflake,
    );
    let (comment, _) = done.sql.split_once("\nSELECT").unwrap();
    assert!(comment.lines().all(|line| line.starts_with("--")));
}

#[test]
fn nulls_and_set_operators_are_spelled_out() {
    for target in ALL {
        assert!(
            clean("SELECT a FROM clicks ORDER BY a DESC", target)
                .ends_with("ORDER BY a DESC NULLS LAST")
        );
    }
    let union = "SELECT a FROM clicks UNION SELECT b FROM clicks";
    assert!(clean(union, Target::BigQuery).contains("UNION DISTINCT SELECT"));
    assert!(clean(union, Target::Redshift).contains("UNION SELECT"));
}

#[test]
fn arithmetic_keeps_its_meaning() {
    assert!(
        clean("SELECT a / b FROM clicks", Target::Redshift)
            .contains("CAST(a AS DOUBLE PRECISION) / b")
    );
    assert!(clean("SELECT a % b FROM clicks", Target::BigQuery).contains("MOD(a, b)"));
    assert!(clean("SELECT a // b FROM clicks", Target::BigQuery).contains("DIV(a, b)"));
    assert_eq!(
        left("SELECT a // b FROM clicks", Target::Snowflake),
        ["a // b"]
    );
    assert!(
        clean("SELECT avg(a) FROM clicks", Target::Redshift)
            .contains("AVG(CAST(a AS DOUBLE PRECISION))")
    );
}

#[test]
fn text_is_escaped_for_the_target() {
    let sql = r"SELECT 'it''s \d' FROM clicks";
    assert!(clean(sql, Target::BigQuery).contains(r"'it\'s \\d'"));
    assert!(clean(sql, Target::Snowflake).contains(r"'it''s \\d'"));
    let quoted = r#"SELECT "a b" FROM clicks"#;
    assert!(clean(quoted, Target::Databricks).contains("`a b`"));
    assert!(clean(quoted, Target::Redshift).contains("\"a b\""));
}

#[test]
fn aggregates_with_a_filter() {
    let sql = "SELECT count(*) FILTER (WHERE a > 1), sum(b) FILTER (WHERE c) FROM clicks";
    let text = clean(sql, Target::Snowflake);
    assert!(text.contains("COUNT(CASE WHEN a > 1 THEN 1 END)"));
    assert!(text.contains("SUM(CASE WHEN c THEN b END)"));
    assert!(clean(sql, Target::ClickHouse).contains("sum(b) FILTER (WHERE c)"));
}

#[test]
fn dates() {
    let sql = "SELECT date_trunc('week', d), date_diff('day', a, b), year(d), d + INTERVAL '3 days' FROM clicks";
    let text = clean(sql, Target::BigQuery);
    assert!(text.contains("DATE_TRUNC(d, ISOWEEK)"));
    assert!(text.contains("DATE_DIFF(CAST(b AS DATE), CAST(a AS DATE), DAY)"));
    assert!(text.contains("EXTRACT(YEAR FROM d)"));
    assert!(text.contains("d + INTERVAL 3 DAY"));
    let text = clean(sql, Target::Snowflake);
    assert!(text.contains("DATEDIFF(DAY, a, b)"));
    assert!(text.contains("d + INTERVAL '3 day'"));
    assert_eq!(
        left(
            "SELECT date_diff('month', a, b) FROM clicks",
            Target::Databricks
        ),
        ["date_diff('month', a, b)"]
    );
}

#[test]
fn text_aggregation_and_windows() {
    let sql = "SELECT string_agg(a, '; ' ORDER BY b) FROM clicks";
    assert!(
        clean(sql, Target::Snowflake)
            .contains("LISTAGG(a, '; ') WITHIN GROUP (ORDER BY b NULLS LAST)")
    );
    assert!(clean(sql, Target::BigQuery).contains("STRING_AGG(a, '; ' ORDER BY b)"));
    let window = "SELECT sum(a) OVER (PARTITION BY b ORDER BY c) FROM clicks";
    assert!(clean(window, Target::Redshift).contains("ROWS UNBOUNDED PRECEDING"));
    assert!(!clean(window, Target::Snowflake).contains("ROWS"));
}

#[test]
fn names_in_scope_are_not_tables() {
    let sql = "WITH raw AS (SELECT a FROM clicks) SELECT * EXCLUDE (a) FROM raw";
    assert!(clean(sql, Target::BigQuery).ends_with("SELECT * EXCEPT (a) FROM raw"));
    // Outside its query the name means the source again.
    let sql = "SELECT * FROM (WITH raw AS (SELECT a FROM clicks) SELECT a FROM raw) x, raw";
    assert_eq!(left(sql, Target::Snowflake), ["raw"]);
}

#[test]
fn an_alias_in_where_is_pointed_out() {
    let sql = "SELECT a + 1 AS n FROM clicks WHERE n > 2";
    assert!(keys(sql, Target::BigQuery).contains(&"workbench.lakehouse.review_alias"));
    assert!(!keys(sql, Target::Snowflake).contains(&"workbench.lakehouse.review_alias"));
}

#[test]
fn only_one_readable_query() {
    for sql in ["SELECT 1; SELECT 2", "DROP TABLE t", "", "SELEC 1"] {
        assert!(translate(sql, Target::Snowflake, &[]).is_err(), "{sql}");
    }
}

#[test]
fn a_typed_table_name_is_only_a_name() {
    for good in [
        "a",
        "db.schema.t",
        "`my-proj.web.t`",
        "\"A b\".t",
        "my-proj.d.t",
    ] {
        assert!(is_table_name(good), "{good}");
    }
    for bad in [
        "",
        "a b",
        "t; DROP TABLE x",
        "a.",
        ".a",
        "a--b",
        "\"a",
        "t)",
        "\"\"",
    ] {
        assert!(!is_table_name(bad), "{bad}");
    }
}

#[test]
fn order_by_all_says_where_nulls_go() {
    for target in [Target::Snowflake, Target::Databricks, Target::ClickHouse] {
        for (order, expected) in [
            ("ALL", "ORDER BY ALL NULLS LAST"),
            ("ALL DESC", "ORDER BY ALL DESC NULLS LAST"),
            ("ALL NULLS FIRST", "ORDER BY ALL NULLS FIRST"),
        ] {
            let sql = format!("SELECT a FROM clicks ORDER BY {order}");
            assert!(clean(&sql, target).ends_with(expected), "{sql} {target:?}");
        }
    }
}

#[test]
fn last_value_stops_at_the_current_row_in_snowflake() {
    let sql = "SELECT last_value(a) OVER (ORDER BY b) FROM clicks";
    let frame = "RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW";
    assert!(clean(sql, Target::Snowflake).contains(frame));
    assert!(!clean(sql, Target::Databricks).contains(frame));
}

#[test]
fn seconds_are_whole_in_databricks() {
    for sql in [
        "SELECT second(a) FROM clicks",
        "SELECT extract(second FROM a) FROM clicks",
    ] {
        assert!(clean(sql, Target::Databricks).contains("second(a)"));
    }
}

#[test]
fn other_answers_are_pointed_out() {
    use Target::*;
    for (sql, target, key) in [
        ("SELECT a % b FROM clicks", ClickHouse, "review_division"),
        (
            "SELECT a / b FROM clicks",
            Snowflake,
            "review_division_digits",
        ),
        (
            "SELECT CAST(a AS INTEGER) FROM clicks",
            Databricks,
            "review_cast",
        ),
        (
            "SELECT a::DECIMAL(9, 2) FROM clicks",
            ClickHouse,
            "review_cast",
        ),
        ("SELECT today() FROM clicks", BigQuery, "review_clock"),
        (
            "SELECT a::TIMESTAMPTZ FROM clicks",
            Redshift,
            "review_clock",
        ),
        ("SELECT dayofweek(a) FROM clicks", Snowflake, "review_week"),
        (
            "SELECT date_trunc('week', a) FROM clicks",
            Snowflake,
            "review_week",
        ),
        (
            "SELECT left(a, -1) FROM clicks",
            Snowflake,
            "review_position",
        ),
        (
            "SELECT substring(a, b, 2) FROM clicks",
            Redshift,
            "review_position",
        ),
        (
            "SELECT string_agg(a, ',' ORDER BY b) FROM clicks",
            BigQuery,
            "review_null_order",
        ),
        (
            "SELECT * FROM clicks a LEFT JOIN clicks b ON a.x = b.x",
            ClickHouse,
            "review_defaults",
        ),
        ("SELECT sum(a) FROM clicks", ClickHouse, "review_defaults"),
        (
            "SELECT a + 1 AS a FROM clicks WHERE a > 5",
            ClickHouse,
            "review_alias_first",
        ),
    ] {
        let key = format!("workbench.lakehouse.{key}");
        assert!(keys(sql, target).contains(&key.as_str()), "{sql}: {key}");
    }
    assert!(keys("SELECT left(a, 2), upper(b) FROM clicks", Snowflake).is_empty());
}
